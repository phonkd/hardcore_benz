# hardcore_benz

A userspace video driver for the HP USB-C Universal Docking Station. It talks to
the dock over USB, encodes the desktop for it, and hands each monitor plugged
into the dock to the compositor as an evdi output, so those screens behave like any other display.

Tested with two 2560x1440 monitors at 100 Hz on the dock's two DisplayPort
outputs, under Hyprland.

## NixOS

```nix
{
  inputs.hardcore_benz = {
    url = "github:phonkd/hardcore_benz";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  # in a NixOS configuration
  imports = [ inputs.hardcore_benz.nixosModules.default ];
  services.hardcore_benz.enable = true;
}
```

The module loads the evdi kernel module, builds the daemon against the same evdi
release (from `boot.kernelPackages`), and runs `hardcore_benz.service` while the
dock is plugged in. Udev starts the service when the dock appears, and it stops
when the dock is unplugged. After you enable it for the first time, replug the
dock or reboot.

| Option | Default | |
|---|---|---|
| `services.hardcore_benz.enable` | `false` | |
| `services.hardcore_benz.package` | built against `boot.kernelPackages.evdi` | |
| `services.hardcore_benz.vendorId` | `"17e9"` | USB vendor id the service starts for |
| `services.hardcore_benz.extraArgs` | `[ ]` | e.g. `[ "--debug" ]` |

Logs: `journalctl -u hardcore_benz`.

## Building and running by hand

```sh
nix build                                 # result/bin/hardcore_benz
nix develop -c cargo build --release      # target/release/hardcore_benz
nix develop -c cargo test --release --workspace
```

```
hardcore_benz [--probe] [--debug]

  --probe   bring the control session up, print the monitors the dock reports, exit
  --debug   verbose protocol and scanout diagnostics
```

It needs the evdi module loaded and write access to the dock's USB device; run
it as root, as the service does. Only one driver can hold the dock at a time.

## Layout

- `kernel/`: a userspace stand-in for the parts of the Linux kernel Rust API
  the protocol code uses (USB through usbfs, crypto, time, logging, work
  items).
- `vino/`: the protocol: session bring-up, the encrypted control channel, EDID
  and mode setting, and the video encoder.
- `hardcore_benz/`: the daemon. It runs the evdi heads and the session,
  command, watchdog and scanout threads.
- `nix/`: the package and the NixOS module.

## Status

Works day to day on the dock above. Not yet tested: suspend/resume, or
unplugging the dock and plugging it back in while the daemon runs. The daemon
never writes dock firmware and never logs key material. The compositor
draws the cursor into the picture, because evdi cannot map the cursor buffer.

## Credits and licence

The protocol code is a userspace port of [Vino](https://github.com/FireBurn/Vino)
by FireBurn (from commit `9342532`). GPL-2.0-only; see [LICENSE](LICENSE).
