Aligns systemd units and app launching with uwsm 0.28.0 and systemd 263. Improves readiness, finalization, environment cleanup, desktop-entry handling, and app-daemon framing. Reuses D-Bus manager proxies and reduces session startup overhead.

## Arch Linux packages

| CPU tier | Asset suffix |
| --- | --- |
| Baseline x86-64 | `-x86_64.pkg.tar.zst` |
| x86-64-v3 | `-x86_64_v3.pkg.tar.zst` |
| x86-64-v4 | `-x86_64_v4.pkg.tar.zst` |
| AMD Zen 4 | `-znver4-x86_64_v4.pkg.tar.zst` |
| AMD Zen 5 | `-znver5-x86_64_v4.pkg.tar.zst` |

Choose the baseline package for stock Arch with its default architecture configuration. Use `pacman -U` with the package for your configured architecture. Verify your download with `SHA256SUMS`.

[Full changelog](https://github.com/delfianto/wsmr/compare/v0.2.2...v0.3.0)
