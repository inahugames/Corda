<p align="center">
  <img src="assets/corda-logo.svg" width="128" height="128" alt="Corda logo">
</p>

<h1 align="center">Corda</h1>

<p align="center">
  <b>Your DualSense, wireless, with everything working.</b><br>
  Haptics, adaptive triggers, the speaker and PS5-style captures, over Bluetooth on Windows.
</p>

<p align="center">
  <a href="https://github.com/inahugames/Corda/releases">Download</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#captures">Captures</a> ·
  <a href="#troubleshooting">Troubleshooting</a>
</p>

<!-- SCREENSHOT: Home screen (full width) -->

Most games only give a DualSense its full feature set over a USB cable. Corda makes a Bluetooth DualSense show up as a wired one, so rumble, haptics, adaptive triggers, the lightbar and the built-in speaker all work without the cord. On top of that it adds what you'd expect from a console: a capture bar on the Create button, recent-gameplay clips and a menu you can drive with the controller.

Corda is free and open source (GPL-3.0-or-later). It is a fork of [OpenDS](https://github.com/Jac0b-Shi/OpenDS) by Jac0b-Shi, which does the Bluetooth-to-USB bridging this project is built on.

## Features

- **Wired features over Bluetooth.** Native haptics, adaptive triggers, rumble, lightbar and speaker audio reach the controller, with the experimental microphone as an option.
- **Capture bar on the Create button.** Press it for a PS5-style bar; hold it for an instant screenshot.
- **Recent gameplay.** The last 1 to 60 minutes are kept, so you can save what just happened as a clip of 15 seconds up to an hour.
- **Recording.** Start and stop a recording of up to an hour from the bar.
- **Console-style interface.** Home, Controller & audio, Captures and Settings, navigable with the controller, keyboard or mouse. Full screen with F11.
- **Wired controllers too (optional).** Turn on **Wired controllers too** under Controller & audio › Connection to use the capture bar and dead zones with a DualSense on a USB cable. Corda then passes the game's haptics and speaker sound through to the controller, which adds a few milliseconds (set with **Wired haptics buffer**). The microphone isn't passed through over USB yet.
- **Stick dead zones.** Separate inner (drift) and outer (full tilt early) dead zones for each stick, under Controller & audio › Sticks, with a live preview. They apply to everything the game receives.
- **Mute button that works.** The mic starts muted with the mute light on; press Mute to go live, like on a PS5 (with the experimental Microphone setting on). The light can also pulse when the battery is low.
- **Starts when you do.** Optionally start the bridge as soon as a Bluetooth DualSense connects, and run in the tray when Windows starts.
- **Quiet notifications.** Soft sounds for the bridge starting, low battery, the capture bar and menus. Each one can be swapped for your own audio file.
- **Advanced tools.** A live input monitor, input history overlay, diagnostics and every setting from OpenDS remain under Settings › Advanced.

## Quick start

1. Download the latest `Corda-…-windows-x64.zip` from [Releases](https://github.com/inahugames/Corda/releases) and extract it to a local folder. Keep every file together. For a fixed install, run `scripts/Install-Corda.ps1` in PowerShell.
2. Pair the DualSense in Windows Bluetooth settings and close any other tool that uses it. If it was paired with another device before, put it in pairing mode first:

   > Make sure the player indicator is off (hold the PS button until it goes dark) and unplug any USB cable. Hold **Create** and press **PS** until the light bar blinks, then pick the controller in Windows Bluetooth settings.

   These steps follow Sony's [official pairing guide](https://www.playstation.com/en-hk/support/hardware/pair-dualsense-controller-bluetooth/).
3. Run `corda.exe`. If drivers are missing, follow the prompt to install USB/IP Win2 and HidHide, then restart Windows.
4. Pick your controller under **Controller & audio**, then start the bridge from **Home**. To skip this next time, turn on **Start when a DualSense connects** in Settings › Startup & window.
5. Launch your game **after** the bridge is running. Games check what the controller can do when they start, so a controller added later may get no haptics or trigger effects.

Closing the window keeps Corda in the tray. Stopping the bridge or exiting releases the controller and makes it visible to Windows again.

Coming from OpenDS? On first start Corda copies your settings, your HidHide recovery state and your start-with-Windows choice.

## Captures

<!-- SCREENSHOT: Capture bar over a game -->

| On the controller | What happens |
| --- | --- |
| Press **Create** | Opens the capture bar |
| Hold **Create** | Takes a screenshot |
| ✕ / ○ in the bar | Choose / close |

Opening the bar also presses Options so the game pauses; unpause it yourself when you're done (this can be turned off on the Captures page). The bar offers your latest capture (opens it), **Recent gameplay**, **Screenshot** and **Start/stop recording**. Create is hidden from games while capture is on; the left half of the touchpad can stand in for it if a game uses it as its map button (Captures page).

- **Only the game is recorded.** Clips and screenshots capture the game's own window, so Discord, notifications or anything on your other monitor never end up in them. The game is whichever window was focused the last time you used the controller, so alt-tabbing away with the mouse doesn't change it. Turn on **Record the whole screen** on the Captures page to capture the full monitor instead.
- **Screenshots** are saved as PNG in `Pictures\Corda`.
- **Clips and recordings** are saved as MP4 (H.264 video, AAC audio with the PC's sound; Corda's own menu and notification sounds are left out where Windows supports it) in `Videos\Corda`. Both folders can be changed.
- **Recent gameplay** keeps 1, 5 (default), 15, 30 or 60 minutes. Up to 15 minutes stays in memory; 30 and 60 minutes are kept in a temporary file on disk.
- **Resolution** ranges from 480p to 4K (1080p by default) and never goes above your screen.
- Video is encoded on your graphics card's hardware encoder through Windows Media Foundation, so it costs very little performance. A GPU with a hardware H.264 encoder is required.

<!-- SCREENSHOT: Captures page -->

## Sounds

Settings › Sounds has separate switches for interface sounds (on the PC) and controller sounds (on the controller's speaker), a volume slider for the controller, and a row for each sound: Bridge started, Low battery, Navigate, Select, Capture bar opens and Screenshot taken. Pick any WAV, MP3, M4A, FLAC or other file Windows can play; keep them short. **Use the built-in sounds** resets them all.

## Commands

The interface covers everyday use. These commands are for scripting:

```powershell
.\corda.exe              # open Corda
.\corda.exe tray         # run in the tray only
.\corda.exe bridge       # bridge in the terminal, Ctrl+C to stop
.\corda.exe bridge 30    # bridge for 30 seconds
.\corda.exe list         # list paired Bluetooth controllers
.\corda.exe doctor       # check drivers and dependencies
.\corda.exe restore      # make a hidden controller visible again
.\corda.exe startup enable | status | disable
```

## Requirements

- Windows 10 (version 2004 or later) or Windows 11, 64-bit, with Bluetooth
- A DualSense or DualSense Edge (one at a time)
- [USB/IP Win2](https://github.com/vadimgrn/usbip-win2), which creates the virtual USB controller
- [HidHide](https://github.com/nefarius/HidHide), which hides the Bluetooth controller so games see only one

`scripts/Install-Drivers.ps1` downloads both from their GitHub releases and checks their SHA-256 and signature before installing (`-Install`). File names and digests are in `scripts/drivers.json`. Release archives already include libVIIPER and Opus.

## Settings file

Settings are stored in `%LOCALAPPDATA%\Corda\corda.ini`. A `corda.ini` next to `corda.exe` takes precedence, which makes Corda portable. The most useful keys:

| Key | Meaning |
| --- | --- |
| `buffer` | Speaker and haptics buffer, 1–128 blocks of about 10.7 ms (default 4). Fewer blocks means less delay but can break up on a weak link; try a few values. |
| `audio` | Speaker audio on or off |
| `haptics_gain` | Haptics strength, 10–20 |
| `edge_as_ds` | Present a DualSense Edge as a standard DualSense |
| `language` | `auto`, or a code such as `en-US` |

Restart the bridge after editing the file. Every setting is also available in the app.

## Troubleshooting

**The controller disappeared from Windows.** HidHide is hiding it. Exiting Corda restores it; after a crash, run `corda.exe restore`.

**No rumble or trigger effects in a game.** Start the bridge before the game. If it still fails, check that Steam Input is turned off for that game, since it takes over the controller.

**Rumble but no speaker sound.** The game sets the speaker volume. Make sure `audio=1`.

**Sound or haptics stutter.** Change the buffer in Settings › Advanced › Connection and feedback, and play the haptics test there after each change. More is not always better.

**The magnifier or on-screen keyboard opens by itself.** Steam's guide chords are turning PS button combinations into shortcuts. In Steam: Settings › Controller › Advanced, clear "Enable controller guide chords".

**Capture says recent gameplay is unavailable.** Check that it is turned on on the Captures page; it only runs while the bridge is on. Details of any encoder error are in the log.

**Anything else.** The log is in `%LOCALAPPDATA%\Corda\logs\corda.log`.

## Building

Requires the Rust MSVC toolchain, the Windows SDK and Git.

```powershell
cargo fetch --locked
cargo test --locked --offline
.\scripts\Build-Release.ps1
```

Rebuilding libVIIPER after changing `vendor/viiper-source` needs Go 1.27.3 and a C compiler: `.\scripts\Build-VIIPER.ps1 -Compiler <path-to-gcc.exe>`. More in the [developer guide](docs/guides/developer-guide.md).

## Documentation

- [User guide](docs/guides/user-guide.md)
- [Live monitor](docs/guides/monitor.md)
- [General settings](docs/guides/settings.md)
- [Microphone](docs/guides/microphone.md)
- [Resident mode](docs/guides/resident.md)
- [Protocol notes](docs/guides/protocol.md)
- [OpenDS changelog](CHANGELOG.md) (history before the fork)

## Credits

Corda builds on the work of these projects:

| Project | Role |
| --- | --- |
| [OpenDS](https://github.com/Jac0b-Shi/OpenDS) by Jac0b-Shi | The bridge Corda is forked from |
| [VIIPER](https://github.com/DualSenseClient/VIIPER) | Virtual USB DualSense device |
| [USB/IP Win2](https://github.com/vadimgrn/usbip-win2) | Virtual USB bus |
| [HidHide](https://github.com/nefarius/HidHide) | Hides the physical controller |
| [Opus](https://opus-codec.org/) | Speaker audio codec |
| [native-windows-gui](https://github.com/gabdube/native-windows-gui) | Advanced settings window |

OpenDS also credits [input-overlay](https://github.com/univrsal/input-overlay) and [3d-controller-overlay](https://github.com/larfingshnew/3d-controller-overlay) as design references, and [zhonghuihong](https://space.bilibili.com/37635277) for documentation on DualSense behaviour on PC.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE) and [THIRD-PARTY.md](THIRD-PARTY.md). Binary distributions must include `vendor/viiper-source`; the release script packages it.

## Legal

DualSense and PlayStation are registered trademarks of Sony Interactive Entertainment Inc. Corda is an unofficial project and is not affiliated with, authorized, sponsored or endorsed by Sony Interactive Entertainment.
