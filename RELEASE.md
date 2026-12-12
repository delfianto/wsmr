# wsmr 0.2.2-1

Initial proper Arch Linux package release.

## Install

```bash
sudo pacman -U wsmr-0.2.2-1-x86_64.pkg.tar.zst
```

## Package

- Package: `wsmr`
- Version: `0.2.2-1`
- Architecture: `x86_64`
- Installs: /usr/bin/wsmr
- Package group: `tc`

The package belongs to the `tc` group. To hold these locally built packages at their
installed version, add this to `/etc/pacman.conf`:

```ini
IgnoreGroup = tc
```

## Contents

- Installs `wsmr` to `/usr/bin` and the Hyprland display-manager entry.

## Notes

See arch/packaging.md for the local packaging details.
