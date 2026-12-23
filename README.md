<p align="center"><img src="docs/banner.png" alt="Storely - every Windows app, never stuck" width="900"></p>

<h3 align="center">The Microsoft Store, but it never gets stuck - and it updates everything else too.</h3>

<p align="center">
  <a href="https://github.com/Ryuu3rs/storely/releases/latest"><img alt="Download Storely" src="https://img.shields.io/badge/Download-Storely%20for%20Windows-1f5fd6?style=for-the-badge&logo=windows&logoColor=white"></a>
  &nbsp;
  <a href="https://ryuu3rs.github.io/storely/"><img alt="Website" src="https://img.shields.io/badge/Website-ryuu3rs.github.io%2Fstorely-2a2f3a?style=for-the-badge"></a>
</p>

<p align="center">
  <a href="https://github.com/Ryuu3rs/storely/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/Ryuu3rs/storely/actions/workflows/ci.yml/badge.svg"></a>
  <img alt="Windows 10 and 11, x64 and ARM64" src="https://img.shields.io/badge/Windows%2010%20%7C%2011-x64%20%7C%20ARM64-0078d4">
  <img alt="Free" src="https://img.shields.io/badge/price-free-success">
  <a href="LICENSE"><img alt="MIT licence" src="https://img.shields.io/badge/licence-MIT-green"></a>
</p>

<p align="center"><img src="docs/demo.gif" alt="Storely in action: home, updates, an app page, a screenshot opened large, the health page" width="900"></p>

Downloads stuck on **Pending**? Updates that never finish? One frozen app blocking all the others? That's Windows'
app installer jamming - and it reloads the stuck job every time you restart, so rebooting doesn't fix it.

**Storely** gets your apps from the same Microsoft servers the Store uses, but installs them its own way: one at a
time, with a jam detector and a one-click **Fix stuck install** that clears stuck jobs for good. Then it keeps _everything_ up to
date - Store apps and your other programs - from one page.

## Storely vs the Microsoft Store

|                                                             | **Storely**                                         | Microsoft Store                        |
| ----------------------------------------------------------- | --------------------------------------------------- | -------------------------------------- |
| Stuck on "Pending" / updates that never finish              | ✅ One install at a time + **Fix stuck install** that clears it | ❌ Can stay stuck, even after restarts |
| Updates your other programs (Chrome, 7-Zip, Steam, Zoom...) | ✅ Same page, through winget                        | ❌                                     |
| Tells you when an update wants new permissions              | ✅ Waits for your OK (camera, mic, files...)        | ❌ Installs silently                   |
| Install an **older version** of an app                      | ✅                                                  | ❌                                     |
| Hold one app, or skip one bad version                       | ✅ Per app                                          | ❌ All or nothing                      |
| Pause, resume, reorder downloads, speed limit               | ✅                                                  | ❌                                     |
| Save an app to a USB stick for an offline PC                | ✅ With everything it needs                         | ❌                                     |
| Remove preinstalled extras (Candy Crush, Clipchamp...)      | ✅ In one go, with **Put back**                     | One at a time, in Settings             |
| Updates the shared Windows runtimes apps depend on          | ✅ Shown separately                                 | Hidden                                 |
| Paid apps and Game Pass                                     | ❌ Needs a licence only the Store can get           | ✅                                     |
| Free and open source, no account, no tracking               | ✅                                                  | -                                      |

### Speed and size

Lower is better in every row. Storely's window is there about 6 times sooner, with a quarter of the memory.

|                                       | **Storely**     | Microsoft Store |
| ------------------------------------- | --------------- | --------------- |
| Time until the window is on screen    | **150 ms**      | 900 ms          |
| Opening an app's page the first time  | **1,300 ms**    | 1,500 ms        |
| Memory on the home page               | **36 MB**       | 152 MB          |
| Size on disk                          | **32 MB**       | 124 MB          |

<sub>Middle result of repeated runs on one Windows 11 PC (Ryzen 7 5800X, December 2026): 17 launches, 9 app pages and 5
memory readings each with Storely 2.0, both apps opened before. Size on disk is Storely 2.1.0. The Store was version 22610.1401, an Insider build. Your times will
differ.</sub>

<p align="center"><img src="docs/screenshots/vs-microsoft-store.png" alt="The same app's page in Storely and in the Microsoft Store" width="900"></p>

## A closer look

<table>
<tr>
<td width="50%"><img src="docs/screenshots/dark-updates.png" alt="Updates"><br><b>Every update in one place.</b> Store apps, the Windows runtimes they need, and your other programs - "Update all" really means all.</td>
<td width="50%"><img src="docs/screenshots/dark-app-9NCBCSZSJRSB.png" alt="App page"><br><b>The whole Store.</b> Charts, categories, search, reviews, screenshots you can click and zoom - and a plain list of what each app is allowed to access.</td>
</tr>
<tr>
<td><img src="docs/screenshots/dark-health.png" alt="Health"><br><b>Spots a jam and clears it.</b> Checks the installer every few minutes, can stop the Store fighting it, cleans up leftovers.</td>
<td><img src="docs/screenshots/light-settings.png" alt="Settings"><br><b>Quietly in the background.</b> Optional updates at sign-in and every 6 hours - as you, never as admin - with quiet hours and wait-for-Wi-Fi/charger.</td>
</tr>
</table>

Also: light and dark themes, holds and rollback, choose the drive apps install to (great for big games), Store links
from websites can open in Storely, export your app list and install it all on a new PC, and a `storely-cli` for
scripting.

## Install

1. **[Download Storely](https://github.com/Ryuu3rs/storely/releases/latest)** - `Storely-Setup-...-x64.exe` for
   most PCs, `-arm64` for Snapdragon/ARM laptops.
2. Run it: Next, Next, Install. Storely goes in the Start menu (right-click it to pin it).

> **"Windows protected your PC"?** Storely is free and its installer isn't code-signed (that costs hundreds a year),
> so Windows doesn't recognise it yet. Click **More info > Run anyway**. Each release has a signed `SHA256SUMS` file
> if you'd like to check you have the genuine download.

Storely updates itself: it tells you when there's a new version and checks the download's signature before
installing it.

## Is it safe?

Yes - and you don't have to take our word for it, the code is all here.

- Store apps only come from Microsoft's own servers, and are checked against Microsoft's fingerprint and signature
  before they install.
- Other programs come through winget, Microsoft's own package manager, which checks each installer too.
- The few things that need admin (like clearing a jam) ask through the normal Windows prompt, and only run code that
  can't be changed without admin rights. Background updates never run as admin.
- No account, no ads, no tracking. Your settings stay on your PC.

Details for the curious: [SECURITY.md](SECURITY.md).

## FAQ

**Do I have to uninstall the Microsoft Store?** No. They live side by side. Storely can switch off the Store's own
automatic updates so the two don't trip over each other (Health page).

**Why can't I get paid apps?** Buying and Game Pass need a licence from your Microsoft account, which only the Store
can get. Free apps - most of the Store - work.

**Is this allowed?** Storely uses the same public services the Store app does, only installs Microsoft-signed
packages from Microsoft, and doesn't get around any licensing. It's an independent project, not made or endorsed by
Microsoft, and Microsoft can change those services at any time (Health > Microsoft's services tests them).

**How do I uninstall it?** Settings > Apps > Storely > Uninstall. It asks whether to keep your settings.

**I used "My Store"** - Storely is its new name. Installing Storely upgrades it and keeps everything.

## Privacy

Nothing is collected. Storely talks to Microsoft's Store and download servers (sending your region, language, Windows
version and the apps it looks up - just like the Store), to winget's sources, to an app's own download server when
you install a desktop app, and to GitHub to check for a new Storely. Everything else stays in
`%LOCALAPPDATA%\Storely` on your PC.

## For developers

- Command line: `storely-cli list | updates | update <app> | queue | health | selftest | export | import`, add
  `--json` for scripting.
- Building and releasing: [CONTRIBUTING.md](CONTRIBUTING.md) (Rust, [Slint](https://slint.dev), Inno Setup). Storely
  1.x was written in Python: see the [v1.3.1 tag](https://github.com/Ryuu3rs/storely/tree/v1.3.1).
- Thanks to [StoreLib](https://github.com/StoreDev/StoreLib), [rg-adguard](https://store.rg-adguard.net/) and
  [winget](https://github.com/microsoft/winget-cli) - Storely builds on what they figured out.

<a href="https://slint.dev"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/made-with-slint-dark.svg"><img src="docs/made-with-slint-light.svg" alt="Made with Slint" height="48"></picture></a>

---

<sub>Storely is an independent project, not affiliated with or endorsed by Microsoft. Microsoft, Windows and
Microsoft Store are trademarks of the Microsoft group of companies.</sub>
