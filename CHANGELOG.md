# Changelog

## [2.1.0] - not released yet

### Added

- App pages have a new look: the app's artwork at the top, the main numbers side by side, bigger screenshots in their own shape, and reviews with stars.
- Click a screenshot to see it large. Scroll or double-click to zoom, drag to move, arrow keys for the next one, Esc to close.

### Changed

- Screenshots of the PC version come before those of phones and consoles.
- Long descriptions open short, with a "Show more" button.
- Requirements that say nothing ("Not specified") or repeat themselves are left out.

## [2.0.2] - 2026-12-22

### Added

- A Cancel button on two questions that only Esc could get out of: "These are open" after Update all, and "Downloads or installs are still running" when you close Storely.

## [2.0.1] - 2026-12-22

### Changed

- Newer versions of five of the libraries inside Storely (tray icon, registry, XML, MD5 and random numbers).

## [2.0.0] - 2026-12-22

Storely has been rewritten as a native Windows program. It looks and works the same, and your settings, history and
downloads carry over, but it no longer brings its own Python and Qt along.

### Faster and smaller

Measured on the same PC, 1.3.1 against 2.0.0:

- The window opens in about 0.1 seconds instead of 1.8.
- Listing your installed apps takes 0.2 seconds instead of 4.4, and an update check 3 seconds instead of 7.5.
- About 40 MB of memory instead of 184.
- 30 MB on disk instead of 140, and an 8 MB download instead of 38.

### New

- **Settings > About > Licences** lists the open-source software inside Storely.

### Fixed

- Apps with a background service that never stops, such as ChatGPT, could not be updated unless you chose "close".
- "Skip version" could be offered for a version older than the one you have.
- Very long version numbers from winget were cut in the wrong place, so the wrong versions were shown.
- "Fix stuck install" now says in plain words when Windows doesn't allow one of its own services to be restarted.
- A Store service that doesn't answer no longer holds up an update for more than 15 seconds.

### Good to know

- 2.0.0 installs over 1.x, either from inside Storely or with the installer. The 1.x source stays under the
  [v1.3.1 tag](https://github.com/Ryuu3rs/storely/tree/v1.3.1).

## [1.3.1] - 2026-10-30

1.3.0 was never published: its build was missing one compiled part and didn't start. 1.3.1 is the same
release, fixed, and every build now checks that the finished app actually loads before it is packaged.

### New

- **Install Storely's own update when you close it**: Settings > Storely updates can get a new version ready in the
  background and install it as Storely closes (Windows asks for admin once). Or pick "Install when I close Storely"
  for one release.
- **Install from folder** now copies the offline package somewhere private first, checks it there and shows you what
  it is before installing: version, permissions, and a clear warning (with an opt-in) if it would replace a newer
  version.
- **Home** gives one status and one button: fix stuck downloads, update everything, or check for updates. Other
  programs (winget) have their own button and a count.
- **Keyboard**: Ctrl+1 to Ctrl+7 jump between pages; focus is visible on buttons, lists and menus.
- Store links (ms-windows-store://) open desktop apps from the Store too, and update links that were set up for the
  old My Store name.

### Fixed

- Some apps (Microsoft News and others) showed an "update" that was really an older version, because the Store
  numbers the package bundle differently from the app inside it. Storely now compares the app's own version and
  never installs an older one unless you pick it.
- Picking a specific version for an app already in Downloads was ignored.
- The download queue could start before Storely knew which apps you have, and a crash mid-save could damage it.
- Health could show "healthy" while Store downloads were failing; it now lists failed and stuck items and can cancel
  them all.
- Your region and language come from Windows instead of defaulting to the US.
- Two Storely windows could download the same file at once; now one waits for the other.
- Choosing an install drive that isn't ready no longer crashes the page.
- winget results like "restart Windows to finish" and "already up to date" are no longer shown as failures, and
  cancelling a winget update stops the whole installer.
- Network problems read as plain words instead of raw connection errors.
- Light theme: checkboxes are clearly visible, and the update badge on app tiles is readable.
- "Unjam" is now **Fix stuck install**, and only shows on an app's page when that app is actually stuck. Buttons that
  need admin carry a shield.
- Quitting while work is running asks first, and says what will resume next time.

### Security

- The self-update installer is locked and re-checked against its signed hash at the moment it starts, so it can't be
  swapped after download.
- The admin helper finds Windows folders from Windows itself (not environment variables), loads only Windows' own
  PowerShell modules, and only talks to a Storely window running as the same user.
- Silent updates keep the choices you made at install time; the installer only removes an old My Store if it really
  is one.
- Release builds are pinned, attested and verified before they are signed and published.

## [1.2.1] - 2026-10-09

### Fixed

- Right after **Unjam**, Windows can take a while to answer while its install services restart. Storely asked it for
  the last boot time through PowerShell and showed a raw "timed out" command when that was slow. Boot time and service
  status now come straight from Windows (instant), the installer-log check is skipped for one round if Windows is busy,
  and any slow answer is reported in plain words.

## [1.2.0] - 2026-10-03

First public release, and a new name: My Store is now **Storely**. Installing it upgrades My Store in place and
keeps your settings, history, holds and wishlist.

### New

- **Your other programs too**: Chrome, 7-Zip, Steam, Zoom and the rest update from the same Updates page, through
  winget.
- **Permission warnings**: if an update wants more access than the version you have (camera, microphone, your files,
  full desktop access...), it waits in Downloads for your OK. Each app's page lists what it can access.
- **Windows runtimes**: shared parts Store apps run on (Visual C++ runtime, UI libraries, .NET Native, Windows App
  Runtime) update on their own.
- **Install an older version** of any Store app Microsoft still serves, and hold it there.
- **Offline copies**: save an app and everything it needs to a folder or USB stick; install it on another PC with no
  internet (Library > Install from folder).
- **Preinstalled extras**: remove Clipchamp, News, Candy Crush and other preinstalled apps for your account, and put
  them back any time (Health).
- **Choose the drive** new apps install to, and move installed apps to another drive.
- **Self-updating**: Storely tells you about new versions and installs them after checking its own signature.
- **Store links**: links to the Microsoft Store can open in Storely instead (optional, you choose it in Windows
  Settings). Paste a Store web link into search to open that app.
- **Light theme**, following Windows or your choice.
- **Notifications with buttons** ("Update all", "Open"), quiet hours, and a wait-for-the-charger option.
- **Service self-test** on the Health page; `storely-cli selftest`, and `--json` output for scripting.
- **Native ARM64 build** alongside x64.

### Fixed

- Updates for apps with date-style versions (XBOX 2608 -> 2609, Store Experience Host) were missed.
- Apps that ship two parallel lines (Realtek Audio Control 1.x and 2.x) are kept on the line you have.
- The background updater could show an admin prompt out of nowhere; updates that need admin now wait for you.
- Downloads and installs now check for free disk space first instead of failing halfway.

### Security

- The admin and SYSTEM helpers are part of the installed program: no scripts are written to disk or run from
  folders other accounts can change. Admin actions refuse to run from a copy standard users can modify.
- SYSTEM work files live in a folder only SYSTEM and Administrators can write to; every input to admin code is
  validated.
- Exact signer and issuer checks for Store packages; desktop installers must be validly signed as well as matching
  the Store's SHA-256.
- Dependencies are pinned by hash; links from Store listings open only if they are web links.

## [1.1.0] - 2026-10-02

My Store: installer build, Store link hand-over, security fixes.

## [1.0.0] - 2026-10-02

My Store: first version.
