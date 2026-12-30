//! Typed blocking D-Bus client for systemd, logind, and notifications.
//!
//! Live calls require session and system buses and are exercised by the Tier B
//! integration tests.

// The D-Bus `Notify` method legitimately takes many parameters.
#![allow(clippy::too_many_arguments)]

use crate::error::{Error, Result};
use crate::filter;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;
use std::thread::sleep;
use std::time::{Duration, Instant};
use zbus::proxy::CacheProperties;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Type, block_on, proxy};

use serde::Deserialize;

/// One entry of `ListUnitsByPatterns` (`a(ssssssouso)`).
#[derive(Debug, Clone, Type, Deserialize)]
pub struct UnitInfo {
    /// Primary unit name.
    pub name: String,
    /// Human-readable description.
    pub description: String,
    /// Load state (loaded/error/…).
    pub load_state: String,
    /// Active state (active/inactive/activating/…).
    pub active_state: String,
    /// Sub state.
    pub sub_state: String,
    /// Unit it is following, if any.
    pub following: String,
    /// Unit object path.
    pub unit_path: OwnedObjectPath,
    /// Queued job id (0 if none).
    pub job_id: u32,
    /// Queued job type.
    pub job_type: String,
    /// Queued job object path.
    pub job_path: OwnedObjectPath,
}

/// One entry of `ListJobs` (`a(usssoo)`).
#[derive(Debug, Clone, Type, Deserialize)]
pub struct JobInfo {
    /// Job id.
    pub id: u32,
    /// Unit the job acts on.
    pub unit: String,
    /// Job type.
    pub job_type: String,
    /// Job state.
    pub state: String,
    /// Job object path.
    pub job_path: OwnedObjectPath,
    /// Unit object path.
    pub unit_path: OwnedObjectPath,
}

/// One entry of logind `ListSessions` (`a(susso)`).
#[derive(Debug, Clone, Type, Deserialize)]
pub struct SessionInfo {
    /// Session id.
    pub session_id: String,
    /// Owner uid.
    pub uid: u32,
    /// Owner user name.
    pub user: String,
    /// Seat id.
    pub seat: String,
    /// Session object path.
    pub path: OwnedObjectPath,
}

/// One entry of logind `ListSessionsEx` (`a(sussussbto)`).
#[derive(Debug, Clone, Type, Deserialize)]
pub struct SessionInfoEx {
    /// Session id.
    pub session_id: String,
    /// Owner uid.
    pub uid: u32,
    /// Owner user name.
    pub user: String,
    /// Seat id.
    pub seat: String,
    /// Session leader PID.
    pub leader: u32,
    /// Session class (`user`, `greeter`, …).
    pub class: String,
    /// TTY device name, if any.
    pub tty: String,
    /// Idle hint.
    pub idle_hint: bool,
    /// Idle hint timestamp in microseconds.
    pub idle_hint_since_usec: u64,
    /// Session object path.
    pub path: OwnedObjectPath,
}

#[proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
pub trait SystemdManager {
    /// Reload the manager configuration.
    fn reload(&self) -> zbus::Result<()>;
    /// Start a unit, returning the queued job path.
    fn start_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;
    /// Get a unit's object path by name.
    fn get_unit(&self, name: &str) -> zbus::Result<OwnedObjectPath>;
    /// Stop a unit, returning the queued job path.
    fn stop_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;
    /// Set activation-environment assignments (`KEY=VALUE`).
    fn set_environment(&self, assignments: Vec<String>) -> zbus::Result<()>;
    /// Unset activation-environment variables by name.
    fn unset_environment(&self, names: Vec<String>) -> zbus::Result<()>;
    /// List units matching states and glob patterns.
    fn list_units_by_patterns(
        &self,
        states: Vec<String>,
        patterns: Vec<String>,
    ) -> zbus::Result<Vec<UnitInfo>>;
    /// List queued jobs.
    fn list_jobs(&self) -> zbus::Result<Vec<JobInfo>>;
    /// The manager activation environment (`KEY=VALUE` array).
    #[zbus(property(emits_changed_signal = "false"))]
    fn environment(&self) -> zbus::Result<Vec<String>>;
    /// Default stdout setting for services.
    #[zbus(
        property(emits_changed_signal = "false"),
        name = "DefaultStandardOutput"
    )]
    fn default_standard_output(&self) -> zbus::Result<String>;
    /// Default stderr setting for services.
    #[zbus(
        property(emits_changed_signal = "false"),
        name = "DefaultStandardError"
    )]
    fn default_standard_error(&self) -> zbus::Result<String>;
}

#[proxy(
    interface = "org.freedesktop.systemd1.Unit",
    default_service = "org.freedesktop.systemd1"
)]
pub trait SystemdUnit {
    /// Unit id (e.g. `dbus-broker.service`).
    #[zbus(property(emits_changed_signal = "false"))]
    fn id(&self) -> zbus::Result<String>;
    /// Active state (active/inactive/activating/…).
    #[zbus(property(emits_changed_signal = "false"), name = "ActiveState")]
    fn active_state(&self) -> zbus::Result<String>;
}

#[proxy(
    interface = "org.freedesktop.systemd1.Service",
    default_service = "org.freedesktop.systemd1"
)]
pub trait SystemdService {
    /// Who may send readiness notifications (`all`/`exec`/`main`/`none`).
    #[zbus(property(emits_changed_signal = "false"), name = "NotifyAccess")]
    fn notify_access(&self) -> zbus::Result<String>;
    /// Start timeout in microseconds.
    #[zbus(property(emits_changed_signal = "false"), name = "TimeoutStartUSec")]
    fn timeout_start_usec(&self) -> zbus::Result<u64>;
}

#[proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
pub trait LogindManager {
    /// List login sessions.
    fn list_sessions(&self) -> zbus::Result<Vec<SessionInfo>>;
    /// List login sessions with extended metadata (systemd >= 256).
    fn list_sessions_ex(&self) -> zbus::Result<Vec<SessionInfoEx>>;
    /// Get a session's object path by id.
    fn get_session(&self, id: &str) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(
    interface = "org.freedesktop.login1.Session",
    default_service = "org.freedesktop.login1"
)]
pub trait LogindSession {
    /// Virtual terminal number.
    #[zbus(property(emits_changed_signal = "false"), name = "VTNr")]
    fn vtnr(&self) -> zbus::Result<u32>;
    /// Session leader PID.
    #[zbus(property(emits_changed_signal = "false"))]
    fn leader(&self) -> zbus::Result<u32>;
    /// Whether the session is remote (not local).
    #[zbus(property(emits_changed_signal = "false"), name = "Remote")]
    fn remote(&self) -> zbus::Result<bool>;
    /// Session class (`user`, `greeter`, …).
    #[zbus(property(emits_changed_signal = "false"), name = "Class")]
    fn class(&self) -> zbus::Result<String>;
    /// Session state (`active`, `online`, `closing`).
    #[zbus(property(emits_changed_signal = "false"), name = "State")]
    fn state(&self) -> zbus::Result<String>;
}

#[proxy(
    interface = "org.freedesktop.DBus",
    default_service = "org.freedesktop.DBus",
    default_path = "/org/freedesktop/DBus"
)]
pub trait DBusDaemon {
    /// Merge variables into the D-Bus activation environment.
    fn update_activation_environment(&self, env: HashMap<String, String>) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
pub trait Notifications {
    /// Post a desktop notification.
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
}

/// Connection to the **session** bus with the systemd-user / D-Bus / notify
/// surface.
pub struct SessionBus {
    conn: Connection,
    manager: SystemdManagerProxy<'static>,
    dbus_broker: OnceLock<bool>,
}

impl SessionBus {
    /// Connect to the session bus and build a reusable systemd manager proxy
    /// with property caching disabled (avoiding `GetAll` storms on single-
    /// property reads).
    pub fn connect() -> Result<Self> {
        let (conn, manager) = block_on(async {
            let conn = Connection::session().await?;
            let manager = SystemdManagerProxy::builder(&conn)
                .cache_properties(CacheProperties::No)
                .build()
                .await?;
            Ok::<_, zbus::Error>((conn, manager))
        })?;
        Ok(Self {
            conn,
            manager,
            dbus_broker: OnceLock::new(),
        })
    }

    /// Read the systemd activation environment, filtered to valid names.
    pub fn systemd_vars(&self) -> Result<BTreeMap<String, String>> {
        let mut map = BTreeMap::new();
        let assignments = block_on(self.manager.environment())?;
        for assignment in assignments {
            if let Some((k, v)) = assignment.split_once('=')
                && filter::keep_name(k)
            {
                map.insert(k.to_string(), v.to_string());
            }
        }
        Ok(map)
    }

    /// Read only the names present in the systemd activation environment,
    /// filtered to valid names, without allocating value strings.
    pub fn systemd_var_names(&self) -> Result<BTreeSet<String>> {
        let mut names = BTreeSet::new();
        let assignments = block_on(self.manager.environment())?;
        for assignment in assignments {
            if let Some((k, _)) = assignment.split_once('=')
                && filter::keep_name(k)
            {
                names.insert(k.to_string());
            }
        }
        Ok(names)
    }

    /// Read `(DefaultStandardOutput, DefaultStandardError)` from systemd.
    pub fn default_stdio(&self) -> Result<(String, String)> {
        block_on(async {
            let out = self.manager.default_standard_output().await?;
            let err = self.manager.default_standard_error().await?;
            Ok::<_, zbus::Error>((out, err))
        })
        .map_err(Into::into)
    }

    /// Whether the running D-Bus daemon is `dbus-broker` (which shares the
    /// systemd activation environment, so the separate D-Bus update is skipped).
    /// Cached per connection after the first successful query.
    pub fn is_dbus_broker(&self) -> Result<bool> {
        if let Some(&cached) = self.dbus_broker.get() {
            return Ok(cached);
        }
        let is_broker = block_on(async {
            let path = self.manager.get_unit("dbus.service").await?;
            let unit = SystemdUnitProxy::builder(&self.conn)
                .path(path)
                .cache_properties(CacheProperties::No)
                .build()
                .await?;
            Ok::<_, zbus::Error>(unit.id().await? == "dbus-broker.service")
        })?;
        let _ = self.dbus_broker.set(is_broker);
        Ok(is_broker)
    }

    /// Export variables to systemd and, for classic dbus-daemon, the D-Bus
    /// activation environment.
    ///
    /// **Ordering:** systemd is updated first, D-Bus second. systemd's
    /// activation environment is what almost everything downstream actually
    /// reads (`EnvironmentFile=`, unit activation, …), so a failure here
    /// leaves nothing applied at all; if the D-Bus step then fails, systemd
    /// is already correct and only the secondary D-Bus copy is left stale —
    /// reported as [`Error::PartialEnvUpdate`] so the caller knows exactly
    /// which side needs a retry. The internal helper is parameterized over
    /// [`EnvUpdateOps`] so the sequence can be tested without a live bus.
    pub fn set_systemd_vars(&self, vars: &BTreeMap<String, String>) -> Result<()> {
        set_systemd_vars_with(self, vars)
    }

    /// Sync variables **only** to classic `dbus-daemon`'s activation
    /// environment. A no-op under `dbus-broker`, which already shares the
    /// systemd activation environment — prevents the readiness watcher from
    /// writing a stale snapshot back over systemd.
    pub fn sync_dbus_vars(&self, vars: &BTreeMap<String, String>) -> Result<()> {
        if vars.is_empty() || self.is_dbus_broker()? {
            return Ok(());
        }
        let map: HashMap<String, String> = vars.clone().into_iter().collect();
        block_on(async {
            DBusDaemonProxy::builder(&self.conn)
                .cache_properties(CacheProperties::No)
                .build()
                .await?
                .update_activation_environment(map)
                .await
        })?;
        Ok(())
    }

    /// Unset variables from systemd and, for classic dbus-daemon, the D-Bus
    /// activation environment.
    ///
    /// **Ordering:** the mirror image of [`Self::set_systemd_vars`] — D-Bus
    /// is cleared first, systemd second, so that if the systemd step fails,
    /// the variable is left *present* on the side almost everything reads
    /// rather than prematurely gone from it. Reported as
    /// [`Error::PartialEnvUpdate`] when the D-Bus step had already succeeded.
    /// The internal `unset_systemd_vars_with` helper contains the testable
    /// sequencing.
    pub fn unset_systemd_vars(&self, names: &[String]) -> Result<()> {
        unset_systemd_vars_with(self, names)
    }

    /// Reload the systemd user manager.
    pub fn reload(&self) -> Result<()> {
        block_on(self.manager.reload())?;
        Ok(())
    }

    /// List units matching states + glob patterns.
    pub fn list_units_by_patterns(
        &self,
        states: &[&str],
        patterns: &[&str],
    ) -> Result<Vec<UnitInfo>> {
        let states = states.iter().map(|s| s.to_string()).collect();
        let patterns = patterns.iter().map(|s| s.to_string()).collect();
        Ok(block_on(
            self.manager.list_units_by_patterns(states, patterns),
        )?)
    }

    /// Start a unit, returning the queued job path.
    pub fn start_unit(&self, name: &str, mode: &str) -> Result<OwnedObjectPath> {
        Ok(block_on(self.manager.start_unit(name, mode))?)
    }

    /// Start a unit with `"replace"` mode, wait for its job to complete, and
    /// confirm it is active or activating.
    pub fn start_unit_and_wait(&self, name: &str, timeout: Duration) -> Result<()> {
        let job = self.start_unit(name, "replace")?;
        self.wait_for_job(&job, name, timeout)?;
        if self
            .list_units_by_patterns(&["active", "activating"], &[name])?
            .is_empty()
        {
            return Err(Error::Resolve(format!("failed to start {name}")));
        }
        Ok(())
    }

    /// Stop a unit, returning the queued job path.
    pub fn stop_unit(&self, name: &str, mode: &str) -> Result<OwnedObjectPath> {
        Ok(block_on(self.manager.stop_unit(name, mode))?)
    }

    /// List queued jobs.
    pub fn list_jobs(&self) -> Result<Vec<JobInfo>> {
        Ok(block_on(self.manager.list_jobs())?)
    }

    /// Post a simple desktop notification.
    pub fn notify(&self, summary: &str, body: &str) -> Result<u32> {
        Ok(block_on(async {
            let proxy = NotificationsProxy::builder(&self.conn)
                .cache_properties(CacheProperties::No)
                .build()
                .await?;
            proxy
                .notify(
                    "wsmr",
                    0,
                    "applications-system",
                    summary,
                    body,
                    Vec::new(),
                    HashMap::new(),
                    -1,
                )
                .await
        })?)
    }

    async fn service(&self, unit: &str) -> zbus::Result<SystemdServiceProxy<'_>> {
        let path = self.manager.get_unit(unit).await?;
        SystemdServiceProxy::builder(&self.conn)
            .path(path)
            .cache_properties(CacheProperties::No)
            .build()
            .await
    }

    /// `NotifyAccess` of a service unit.
    pub fn service_notify_access(&self, unit: &str) -> Result<String> {
        Ok(block_on(async {
            self.service(unit).await?.notify_access().await
        })?)
    }

    /// `TimeoutStartUSec` of a service unit (microseconds).
    pub fn service_timeout_start_usec(&self, unit: &str) -> Result<u64> {
        Ok(block_on(async {
            self.service(unit).await?.timeout_start_usec().await
        })?)
    }

    /// Name of the active/activating `wayland-wm@*.service`, if any.
    pub fn active_wm_unit(&self) -> Result<Option<String>> {
        let units =
            self.list_units_by_patterns(&["active", "activating"], &["wayland-wm@*.service"])?;
        Ok(units.into_iter().next().map(|u| u.name))
    }

    /// Wait until the job queue no longer contains `job` (poll), or `timeout`
    /// elapses. Used after `reload`/`stop_unit`. `unit` is only for the
    /// timeout error message (systemd job objects don't carry the unit name
    /// back). The wait is bounded because a stuck job must not hang the caller
    /// forever.
    ///
    /// Polling `ListJobs` also handles jobs that finish before this wait starts.
    pub fn wait_for_job(&self, job: &OwnedObjectPath, unit: &str, timeout: Duration) -> Result<()> {
        const STEPS_MS: &[u64] = &[5, 10, 25, 50, 100];
        let start = Instant::now();
        let mut step_idx = 0usize;
        loop {
            if !self.list_jobs()?.iter().any(|j| &j.job_path == job) {
                return Ok(());
            }
            let elapsed = start.elapsed();
            if elapsed >= timeout {
                return Err(Error::Resolve(format!(
                    "timed out after {timeout:?} waiting for {unit}'s systemd job to complete"
                )));
            }
            let step = Duration::from_millis(STEPS_MS[step_idx]);
            step_idx = (step_idx + 1).min(STEPS_MS.len() - 1);
            sleep(step.min(timeout.saturating_sub(elapsed)));
        }
    }
}

/// Connection to the **system** bus with the logind and systemd-system surface.
pub struct SystemBus {
    conn: Connection,
    logind: LogindManagerProxy<'static>,
    systemd: SystemdManagerProxy<'static>,
}

impl SystemBus {
    /// Connect to the system bus and build reusable logind and systemd proxies
    /// with property caching disabled.
    pub fn connect() -> Result<Self> {
        let (conn, logind, systemd) = block_on(async {
            let conn = Connection::system().await?;
            let logind = LogindManagerProxy::builder(&conn)
                .cache_properties(CacheProperties::No)
                .build()
                .await?;
            let systemd = SystemdManagerProxy::builder(&conn)
                .cache_properties(CacheProperties::No)
                .build()
                .await?;
            Ok::<_, zbus::Error>((conn, logind, systemd))
        })?;
        Ok(Self {
            conn,
            logind,
            systemd,
        })
    }

    /// List login sessions.
    pub fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        Ok(block_on(self.logind.list_sessions())?)
    }

    async fn session(&self, id: &str) -> zbus::Result<LogindSessionProxy<'_>> {
        let path = self.logind.get_session(id).await?;
        LogindSessionProxy::builder(&self.conn)
            .path(path)
            .cache_properties(CacheProperties::No)
            .build()
            .await
    }

    /// VT number of a login session.
    pub fn session_vtnr(&self, id: &str) -> Result<u32> {
        Ok(block_on(async { self.session(id).await?.vtnr().await })?)
    }

    /// Leader PID of a login session.
    pub fn session_leader(&self, id: &str) -> Result<u32> {
        Ok(block_on(async { self.session(id).await?.leader().await })?)
    }

    /// Whether a login session is remote.
    pub fn session_remote(&self, id: &str) -> Result<bool> {
        Ok(block_on(async { self.session(id).await?.remote().await })?)
    }

    /// Find the login session on a given VT for the current user. Returns
    /// `(session_id, seat_id)`. Uses `ListSessionsEx` when available
    /// (systemd >= 256) to filter `Class == "user"` in one call, falling back
    /// to `ListSessions` on older systemd releases, and prefers non-`"closing"`
    /// sessions over lingering closing ones on the same VT.
    pub fn session_by_vt(&self, vtnr: u32) -> Result<Option<(String, String)>> {
        let uid = current_uid();
        let candidates: Vec<(String, String, OwnedObjectPath, Option<String>)> =
            match block_on(self.logind.list_sessions_ex()) {
                Ok(ex) => ex
                    .into_iter()
                    .filter(|s| s.uid == uid)
                    .map(|s| (s.session_id, s.seat, s.path, Some(s.class)))
                    .collect(),
                Err(_) => self
                    .list_sessions()?
                    .into_iter()
                    .filter(|s| s.uid == uid)
                    .map(|s| (s.session_id, s.seat, s.path, None))
                    .collect(),
            };

        let mut closing_match: Option<(String, String)> = None;
        for (session_id, seat, path, known_class) in candidates {
            let Ok(proxy) = block_on(
                LogindSessionProxy::builder(&self.conn)
                    .path(path)
                    .cache_properties(CacheProperties::No)
                    .build(),
            ) else {
                continue;
            };
            let class = match known_class {
                Some(c) => c,
                None => block_on(proxy.class()).unwrap_or_default(),
            };
            if class != "user" {
                continue;
            }
            if let Ok(v) = block_on(proxy.vtnr())
                && v == vtnr
            {
                let state = block_on(proxy.state()).unwrap_or_default();
                if state != "closing" {
                    return Ok(Some((session_id, seat)));
                }
                if closing_match.is_none() {
                    closing_match = Some((session_id, seat));
                }
            }
        }
        Ok(closing_match)
    }
}

/// Session/logind lookup used while `prepare-env` resolves the login session,
/// abstracted so its branching logic is unit-testable without a live system
/// bus. `SystemBus` is the production implementation; tests inject a fake.
/// See `session::check::Probes` for the same pattern applied more broadly.
pub trait SessionLookup {
    /// Resolve `(session_id, seat)` for the login session on `vt`, if any.
    fn session_by_vt(&self, vt: u32) -> Result<Option<(String, String)>>;
}

impl SessionLookup for SystemBus {
    fn session_by_vt(&self, vt: u32) -> Result<Option<(String, String)>> {
        SystemBus::session_by_vt(self, vt)
    }
}

/// Session-bus operations [`crate::session::start::run`] needs before it
/// becomes the session anchor, abstracted so its double-start-refusal and
/// reload-failure branches are unit-testable without a live session bus.
/// `SessionBus` is the production implementation; tests inject a fake. Same
/// pattern as [`SessionLookup`], scoped to what `start`'s pre-exec steps use.
pub trait SessionOps {
    /// Same contract as [`SessionBus::list_units_by_patterns`].
    fn list_units_by_patterns(&self, states: &[&str], patterns: &[&str]) -> Result<Vec<UnitInfo>>;
    /// Same contract as [`SessionBus::reload`].
    fn reload(&self) -> Result<()>;
    /// Start `wayland-session-bindpid@<pid>.service` and wait until it is running.
    fn start_bindpid(&self, pid: u32) -> Result<()>;
}

impl SessionOps for SessionBus {
    fn list_units_by_patterns(&self, states: &[&str], patterns: &[&str]) -> Result<Vec<UnitInfo>> {
        SessionBus::list_units_by_patterns(self, states, patterns)
    }
    fn reload(&self) -> Result<()> {
        SessionBus::reload(self)
    }
    fn start_bindpid(&self, pid: u32) -> Result<()> {
        self.start_unit_and_wait(
            &format!("wayland-session-bindpid@{pid}.service"),
            Duration::from_secs(10),
        )
    }
}

/// The D-Bus primitives behind [`SessionBus::set_systemd_vars`]/
/// [`SessionBus::unset_systemd_vars`], abstracted so their partial-failure
/// sequencing is unit-testable without a live session bus. `SessionBus` is
/// the production implementation; tests inject a fake.
pub trait EnvUpdateOps {
    /// Same contract as the `SystemdManager.SetEnvironment` D-Bus call.
    fn set_environment(&self, assignments: Vec<String>) -> zbus::Result<()>;
    /// Same contract as the `SystemdManager.UnsetEnvironment` D-Bus call.
    fn unset_environment(&self, names: Vec<String>) -> zbus::Result<()>;
    /// Same contract as [`SessionBus::is_dbus_broker`].
    fn is_dbus_broker(&self) -> Result<bool>;
    /// Same contract as the `DBus.UpdateActivationEnvironment` D-Bus call.
    fn update_activation_environment(&self, env: HashMap<String, String>) -> zbus::Result<()>;
}

impl EnvUpdateOps for SessionBus {
    fn set_environment(&self, assignments: Vec<String>) -> zbus::Result<()> {
        block_on(self.manager.set_environment(assignments))
    }
    fn unset_environment(&self, names: Vec<String>) -> zbus::Result<()> {
        block_on(self.manager.unset_environment(names))
    }
    fn is_dbus_broker(&self) -> Result<bool> {
        SessionBus::is_dbus_broker(self)
    }
    fn update_activation_environment(&self, env: HashMap<String, String>) -> zbus::Result<()> {
        block_on(async {
            DBusDaemonProxy::builder(&self.conn)
                .cache_properties(CacheProperties::No)
                .build()
                .await?
                .update_activation_environment(env)
                .await
        })
    }
}

/// Sequencing for [`SessionBus::set_systemd_vars`] — see its doc comment for
/// the ordering rationale.
fn set_systemd_vars_with(ops: &impl EnvUpdateOps, vars: &BTreeMap<String, String>) -> Result<()> {
    let assignments: Vec<String> = vars.iter().map(|(k, v)| format!("{k}={v}")).collect();
    ops.set_environment(assignments)?;
    if !ops.is_dbus_broker()? {
        let map: HashMap<String, String> = vars.clone().into_iter().collect();
        ops.update_activation_environment(map)
            .map_err(|source| Error::PartialEnvUpdate {
                operation: "set",
                applied: "systemd",
                failed: "the D-Bus daemon",
                source: Box::new(source),
            })?;
    }
    Ok(())
}

/// Sequencing for [`SessionBus::unset_systemd_vars`] — see its doc comment
/// for the ordering rationale.
fn unset_systemd_vars_with(ops: &impl EnvUpdateOps, names: &[String]) -> Result<()> {
    let dbus_already_cleared = !ops.is_dbus_broker()?;
    if dbus_already_cleared {
        let map: HashMap<String, String> =
            names.iter().map(|n| (n.clone(), String::new())).collect();
        ops.update_activation_environment(map)?;
    }
    ops.unset_environment(names.to_vec()).map_err(|source| {
        if dbus_already_cleared {
            Error::PartialEnvUpdate {
                operation: "unset",
                applied: "the D-Bus daemon",
                failed: "systemd",
                source: Box::new(source),
            }
        } else {
            Error::Dbus(source)
        }
    })?;
    Ok(())
}

/// Session-bus operations [`crate::session::state`] needs to restore/clear
/// the activation environment, abstracted so `begin_generation`/
/// `end_generation` are unit-testable without a live session bus.
/// `SessionBus` is the production implementation; tests inject a fake. Same
/// pattern as [`SessionOps`]/[`EnvUpdateOps`], scoped to what `state.rs`'s
/// restore-and-clear path uses.
pub trait StateOps {
    /// Same contract as [`SessionBus::systemd_vars`].
    fn systemd_vars(&self) -> Result<BTreeMap<String, String>>;
    /// Same contract as [`SessionBus::systemd_var_names`].
    fn systemd_var_names(&self) -> Result<BTreeSet<String>> {
        Ok(self.systemd_vars()?.into_keys().collect())
    }
    /// Same contract as [`SessionBus::set_systemd_vars`].
    fn set_systemd_vars(&self, vars: &BTreeMap<String, String>) -> Result<()>;
    /// Same contract as [`SessionBus::unset_systemd_vars`].
    fn unset_systemd_vars(&self, names: &[String]) -> Result<()>;
}

impl StateOps for SessionBus {
    fn systemd_vars(&self) -> Result<BTreeMap<String, String>> {
        SessionBus::systemd_vars(self)
    }
    fn systemd_var_names(&self) -> Result<BTreeSet<String>> {
        SessionBus::systemd_var_names(self)
    }
    fn set_systemd_vars(&self, vars: &BTreeMap<String, String>) -> Result<()> {
        SessionBus::set_systemd_vars(self, vars)
    }
    fn unset_systemd_vars(&self, names: &[String]) -> Result<()> {
        SessionBus::unset_systemd_vars(self, names)
    }
}

/// D-Bus operations needed to wait on a systemd unit without blocking when no
/// job is queued for it. `SystemBus` is the production implementation; tests
/// inject a fake.
pub trait UnitWaitOps {
    /// Whether `unit` currently has an `ActiveState` in `states`.
    fn unit_in_states(&self, unit: &str, states: &[&str]) -> Result<bool>;
    /// Whether a matching `start` (`want_active`) or `stop` job is queued.
    fn unit_job_queued(&self, unit: &str, want_active: bool) -> Result<bool>;
}

impl UnitWaitOps for SystemBus {
    fn unit_in_states(&self, unit: &str, states: &[&str]) -> Result<bool> {
        let states_vec = states.iter().map(|s| (*s).to_string()).collect();
        let units = block_on(
            self.systemd
                .list_units_by_patterns(states_vec, vec![unit.to_string()]),
        )?;
        Ok(!units.is_empty())
    }

    fn unit_job_queued(&self, unit: &str, want_active: bool) -> Result<bool> {
        let want_job = if want_active { "start" } else { "stop" };
        let jobs = block_on(self.systemd.list_jobs())?;
        Ok(jobs
            .iter()
            .any(|j| j.unit == unit && j.job_type == want_job))
    }
}

impl SystemBus {
    /// Poll a system unit until its `ActiveState` is in `states`, it has no
    /// matching queued job (returning `false` immediately, matching upstream
    /// `uwsm`), or until `timeout` elapses.
    pub fn wait_for_unit(&self, unit: &str, states: &[&str], timeout: Duration) -> Result<bool> {
        wait_for_unit_with(self, unit, states, timeout, false)
    }

    /// Same as [`Self::wait_for_unit`], suppressing queue-wait progress messages
    /// when `quiet` is `true`.
    pub fn wait_for_unit_quiet(
        &self,
        unit: &str,
        states: &[&str],
        timeout: Duration,
        quiet: bool,
    ) -> Result<bool> {
        wait_for_unit_with(self, unit, states, timeout, quiet)
    }
}

/// Core of [`SystemBus::wait_for_unit`], parameterized over [`UnitWaitOps`] for
/// deterministic unit tests.
pub fn wait_for_unit_with(
    ops: &impl UnitWaitOps,
    unit: &str,
    states: &[&str],
    timeout: Duration,
    quiet: bool,
) -> Result<bool> {
    if ops.unit_in_states(unit, states)? {
        return Ok(true);
    }
    if timeout.is_zero() {
        return Ok(false);
    }
    let want_active = states.iter().any(|s| matches!(*s, "active" | "activating"));
    let start = Instant::now();
    let mut announced = false;
    while start.elapsed() < timeout {
        if !ops.unit_job_queued(unit, want_active)? {
            break;
        }
        if !announced && !quiet {
            announced = true;
            let msg = format!("{unit} is queued, waiting up to {}s...", timeout.as_secs());
            eprintln!("wsmr: {msg}");
            crate::session::log_notice_to_journal(&format!("wsmr: {msg}"));
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        sleep(Duration::from_millis(100).min(remaining));
    }
    ops.unit_in_states(unit, states)
}

/// Extract the compositor ID from a `wayland-wm@<id>.service` unit name.
pub fn extract_wm_id(unit: &str) -> Option<String> {
    unit.strip_prefix("wayland-wm@")
        .and_then(|s| s.strip_suffix(".service"))
        .map(str::to_string)
}

// SAFETY: getuid() is always safe — it cannot fail and touches no memory.
fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_wm_id_parses() {
        assert_eq!(
            extract_wm_id("wayland-wm@sway.service").as_deref(),
            Some("sway")
        );
        assert_eq!(
            extract_wm_id("wayland-wm@my\\x2dcomp.service").as_deref(),
            Some("my\\x2dcomp")
        );
        assert_eq!(extract_wm_id("other.service"), None);
    }

    #[derive(Default)]
    struct FakeEnvOps {
        set_fails: bool,
        unset_fails: bool,
        dbus_broker: bool,
        update_fails: bool,
    }

    impl EnvUpdateOps for FakeEnvOps {
        fn set_environment(&self, _assignments: Vec<String>) -> zbus::Result<()> {
            if self.set_fails {
                Err(zbus::Error::Failure("set failed".into()))
            } else {
                Ok(())
            }
        }
        fn unset_environment(&self, _names: Vec<String>) -> zbus::Result<()> {
            if self.unset_fails {
                Err(zbus::Error::Failure("unset failed".into()))
            } else {
                Ok(())
            }
        }
        fn is_dbus_broker(&self) -> Result<bool> {
            Ok(self.dbus_broker)
        }
        fn update_activation_environment(&self, _env: HashMap<String, String>) -> zbus::Result<()> {
            if self.update_fails {
                Err(zbus::Error::Failure("update failed".into()))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn set_systemd_vars_with_reports_partial_update_when_dbus_step_fails() {
        let ops = FakeEnvOps {
            update_fails: true,
            ..Default::default()
        };
        let err = set_systemd_vars_with(&ops, &BTreeMap::new()).unwrap_err();
        match err {
            Error::PartialEnvUpdate {
                operation,
                applied,
                failed,
                ..
            } => {
                assert_eq!(operation, "set");
                assert_eq!(applied, "systemd");
                assert_eq!(failed, "the D-Bus daemon");
            }
            other => panic!("expected PartialEnvUpdate, got {other:?}"),
        }
    }

    #[test]
    fn set_systemd_vars_with_skips_dbus_step_under_dbus_broker() {
        // dbus-broker shares the systemd activation environment, so the
        // separate D-Bus update is skipped entirely — update_fails must
        // never even be consulted.
        let ops = FakeEnvOps {
            dbus_broker: true,
            update_fails: true,
            ..Default::default()
        };
        assert!(set_systemd_vars_with(&ops, &BTreeMap::new()).is_ok());
    }

    #[test]
    fn set_systemd_vars_with_propagates_the_systemd_step_failure_plainly() {
        let ops = FakeEnvOps {
            set_fails: true,
            ..Default::default()
        };
        let err = set_systemd_vars_with(&ops, &BTreeMap::new()).unwrap_err();
        assert!(matches!(err, Error::Dbus(_)));
    }

    #[test]
    fn unset_systemd_vars_with_reports_partial_update_when_systemd_step_fails() {
        let ops = FakeEnvOps {
            unset_fails: true,
            ..Default::default()
        };
        let err = unset_systemd_vars_with(&ops, &[]).unwrap_err();
        match err {
            Error::PartialEnvUpdate {
                operation,
                applied,
                failed,
                ..
            } => {
                assert_eq!(operation, "unset");
                assert_eq!(applied, "the D-Bus daemon");
                assert_eq!(failed, "systemd");
            }
            other => panic!("expected PartialEnvUpdate, got {other:?}"),
        }
    }

    #[test]
    fn unset_systemd_vars_with_reports_plain_dbus_error_under_dbus_broker() {
        // dbus_broker: true means the D-Bus step is skipped, so a failing
        // systemd unset can't have left the D-Bus side ahead of it — it's
        // just a plain failure, not a partial-update situation.
        let ops = FakeEnvOps {
            dbus_broker: true,
            unset_fails: true,
            ..Default::default()
        };
        let err = unset_systemd_vars_with(&ops, &[]).unwrap_err();
        assert!(matches!(err, Error::Dbus(_)));
    }

    struct FakeWaitOps {
        active_at_poll: Option<usize>,
        queued_polls: usize,
        polls: std::cell::Cell<usize>,
    }

    impl UnitWaitOps for FakeWaitOps {
        fn unit_in_states(&self, _unit: &str, _states: &[&str]) -> Result<bool> {
            let p = self.polls.get();
            Ok(self.active_at_poll.is_some_and(|at| p >= at))
        }

        fn unit_job_queued(&self, _unit: &str, _want_active: bool) -> Result<bool> {
            let p = self.polls.get();
            self.polls.set(p + 1);
            Ok(p < self.queued_polls)
        }
    }

    #[test]
    fn wait_for_unit_with_returns_true_immediately_when_active() {
        let ops = FakeWaitOps {
            active_at_poll: Some(0),
            queued_polls: 0,
            polls: std::cell::Cell::new(0),
        };
        assert!(
            wait_for_unit_with(
                &ops,
                "graphical.target",
                &["active", "activating"],
                Duration::from_secs(60),
                true
            )
            .unwrap()
        );
        assert_eq!(ops.polls.get(), 0);
    }

    #[test]
    fn wait_for_unit_with_breaks_immediately_when_unqueued() {
        let ops = FakeWaitOps {
            active_at_poll: None,
            queued_polls: 0,
            polls: std::cell::Cell::new(0),
        };
        let start = Instant::now();
        assert!(
            !wait_for_unit_with(
                &ops,
                "graphical.target",
                &["active", "activating"],
                Duration::from_secs(60),
                true
            )
            .unwrap()
        );
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(ops.polls.get(), 1);
    }

    #[test]
    fn wait_for_unit_with_waits_for_queued_unit_to_finish() {
        let ops = FakeWaitOps {
            active_at_poll: Some(2),
            queued_polls: 2,
            polls: std::cell::Cell::new(0),
        };
        assert!(
            wait_for_unit_with(
                &ops,
                "graphical.target",
                &["active", "activating"],
                Duration::from_secs(5),
                true
            )
            .unwrap()
        );
    }

    #[test]
    fn wait_for_unit_with_times_out_when_still_queued() {
        let ops = FakeWaitOps {
            active_at_poll: None,
            queued_polls: 100,
            polls: std::cell::Cell::new(0),
        };
        assert!(
            !wait_for_unit_with(
                &ops,
                "graphical.target",
                &["active", "activating"],
                Duration::from_millis(120),
                true
            )
            .unwrap()
        );
    }
}
