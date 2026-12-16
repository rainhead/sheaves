# Working on Sheaves

A time tracker for the Mac's menu bar and GNOME's top bar, which keeps its time in a
self-hosted Kimai server. `crates/sheaves-core`, in Rust, holds everything but the
views, so both apps share it; `Packages/SheavesCore` is that core as Swift sees it,
`Apps/Mac` is the AppKit and SwiftUI shell, and `crates/sheaves-gnome` is the GNOME
app. The server needs the Sheaves plugin, which is PHP, in
`deploy/kimai/plugins/SheavesBundle`.

## Commands

On the Mac, the `Makefile` runs the first two steps for you:

```sh
make build                                         # core, project, then the app
make run                                           # build, quit Sheaves, open the new build
make test                                          # Rust core, Swift core, Mac app; not GNOME
```

The steps it runs, and the rest:

```sh
Scripts/build-xcframework.sh                       # after changing anything in crates/
xcodegen generate                                  # after adding or removing ANY file
cargo test                                         # core logic, against a Kimai held in memory
swift test --package-path Packages/SheavesCore     # bindings, Keychain, formatting
xcodebuild -project Sheaves.xcodeproj -scheme Sheaves \
  -destination 'platform=macOS' test               # app logic
/usr/bin/log show --last 5m --info \
  --predicate 'subsystem == "com.rainhead.Sheaves"'   # what the app did
Scripts/package-release.sh                         # what a release ships
Scripts/render-mac-app-icon.sh                     # after changing icons/com.rainhead.Sheaves.svg
```

On Hostess (Ubuntu, GNOME), in `~/dev/sheaves`:

```sh
cargo test -p sheaves-gnome                        # the GNOME app; not a default member
cargo run -p sheaves-gnome                         # into the session, if run from it
SHEAVES_RENDER=docs/images cargo run -p sheaves-gnome   # the window, from the demo account
deploy/kimai/kimai up                              # the Kimai server; see its README
```

The contract tests run the core against a real Kimai with the plugin, and the PHP
is only exercised there. Run them before every Kimai upgrade and after any change
to the plugin, against a test server and a test user's token kept in a file:

```sh
SHEAVES_CONTRACT_SERVER=http://127.0.0.1:8020 \
SHEAVES_CONTRACT_TOKEN_FILE=<file holding the token> \
  run-tests cargo test -p sheaves-core --test contract
```

They make their entries on a random day in 2001, delete them afterwards, and
refuse to run while the account has a running timer.

Over SSH, launch into the logged-in session with `XDG_RUNTIME_DIR=/run/user/$(id -u)
WAYLAND_DISPLAY=wayland-0 DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus`.

Signing lives in `Config/Local.xcconfig` (git-ignored, see the example beside it).

Sheaves moved from Harvest to a Kimai server on Hostess, in phases;
`docs/kimai-port.md` is the plan and records what each phase decided. The port to
GNOME ran the same way, and `docs/gnome-port.md` records it.

## Platform traps that have already cost a day

Each of these produced a bug that shipped past review or a green build that proved
nothing. They are listed with their symptom, because that is how you will meet them.

- **Carbon key-code constants are not ordered.** `kVK_F1` is 122 and `kVK_F12` is
  111, so `case kVK_F1...kVK_F12` builds an invalid range and *traps at runtime* the
  moment the pattern is evaluated — for every key, not only function keys. Look key
  codes up; never match a range of them.
- **An AppKit entry point has no main menu, so ⌘V does nothing.** AppKit routes
  ⌘X/C/V/A/Z to text fields as menu key equivalents. `AppDelegate.installMainMenu`
  exists solely to carry them; an accessory app never shows it. Symptom: pasting
  into a text field silently fails.
- **`MenuBarExtra` cannot be opened programmatically, and `SettingsLink` does not
  work inside its popover** — the link renders as inert text with an I-beam cursor.
  Both are why the status item and its panel are hand-rolled AppKit.
- **`NSPopover` always draws an arrow.** Menu bar extras do not have one, so the
  panel is a borderless `NSPanel`. A titled panel with a hidden title still reserves
  and paints its titlebar strip, which looks like unexplained whitespace.
- **`NSPopover`/`NSPanel` position themselves from their content size at show time,**
  and SwiftUI reports no size until it has laid out. Size first, then position, or
  the panel opens off the top of the screen.
- **The data-protection Keychain needs a team-signed entitlement on macOS.** Asking
  for it in an ad-hoc build fails with `errSecMissingEntitlement` (-34018). macOS
  uses the file Keychain; iOS keeps the data-protection one.
- **A status bar button ignores `contentTintColor`.** It draws a template image in
  the menu bar's own text colour, so the obvious way to tint the glyph compiles,
  runs, and changes nothing on screen. Colour it into the image and clear
  `isTemplate`. Symptom: a state that was supposed to be coloured looks identical.
- **A status item's click event lies about where it landed.** On macOS 27 both
  `NSEvent.locationInWindow` and the underlying `CGEvent` report the *centre of the
  item* for every click. Symptom: the menu bar stop/play icon opened the panel like
  the rest of the item and never toggled. Read `NSEvent.mouseLocation` instead.
- **`NSScreen.main` is the *key window's* screen,** not the active one. An accessory
  app has no key window when a hotkey fires, so it silently means "primary display".
  Use the screen under `NSEvent.mouseLocation`.
- **A SwiftUI field that is *removed* gets no commit callback.** `onSubmit` fires
  for ⏎ and nothing else, so a field closed because something else opened simply
  goes, and what was typed goes with it. Commit from `onDisappear` and let Escape
  flag the discard on its way out. Symptom: type a duration, click the notes
  beside it, and the duration reverts.
- **`onKeyPress(.delete)` never fires for ⌫.** SwiftUI's `.delete` is U+0008; the
  Mac's backspace key sends U+007F. Use `onDeleteCommand`, which both delete keys
  raise. Symptom: it builds, and pressing ⌫ does nothing.
- **GNOME turns the tray off while the screen is locked.** Ubuntu's AppIndicator
  extension does not run on the lock screen, so `org.kde.StatusNotifierWatcher`
  leaves the session bus at every lock and every item with it. An item that
  registers once and never again disappears for good after the first lock.
  Symptom over SSH: "The name org.kde.StatusNotifierWatcher was not provided".
- **GNOME raises a window only with the shell's activation token.** A window
  presented on a D-Bus call, such as a click in the top bar, is held back: GNOME
  posts "Sheaves is ready" instead, and places the window from the monitor's top
  left corner, under the dock. The AppIndicator extension sends a token through
  `ProvideXdgActivationToken` before each click; hand it to `set_startup_id`
  before `present`. A launch from the dock or app grid while Sheaves is running
  reaches the running instance as a command line, with its token in the
  platform data (`activation-token`); it needs the same treatment. A window
  that nobody asked for, such as the absence prompt, has no token to use: send
  a notification, whose click brings a token.
- **`hidesOnDeactivate` only hides a window until the app is next active.** AppKit
  keeps reporting it as visible while it is off screen, and puts it back at the
  next activation, which clicking the status item causes. Symptom: quick entry
  needed the hotkey twice after a click elsewhere, then came back beside the menu
  bar panel. Order the window out when it resigns key instead.
- **Arm window-dismissal watchers a run loop late.** Armed synchronously, the click
  that opened a panel can still be in flight and close it again.

## Testing traps

- **`xcodegen generate` after adding a file.** XcodeGen enumerates at generation
  time, so a new test file is silently absent from the target.
- **Entitlements live in `project.yml`.** `xcodegen generate` rewrites
  `Apps/Mac/Resources/Sheaves.entitlements` from it, so an edit made to that file
  vanishes at the next generation, and the build still succeeds.
- **"Executed 0 tests" with `TEST SUCCEEDED` is a failure,** unless Swift Testing
  then reports a count above zero ("Test run with 33 tests … passed"). The app's
  tests use Swift Testing, so XCTest's count there is always 0.
- **Over SSH, the Mac's login keychain stays locked,** so `make test` fails there
  twice: `KeychainStoreTests` in `swift test` cannot save a token, and `CodeSign`
  fails with `errSecInternalComponent`. Run the app's tests alone, on an ad-hoc
  build in a folder of its own: add `-derivedDataPath "$(mktemp -d)"
  CODE_SIGN_IDENTITY=- DEVELOPMENT_TEAM=` to `xcodebuild … test`. That also leaves
  the Debug app the user runs untouched. The Keychain tests need the desk.
- **System Events' `keystroke`/`key code` does not trigger a Carbon global hotkey.**
  Post a real `CGEvent` to `.cghidEventTap` instead. A synthetic click also trips
  global event monitors that a real click in this app would not.
- **Assert the request, not the request count.** Several tests here once passed
  because a *discarded* mutation looked identical to a delivered one. Check the
  method and body.

## Conventions

- Anything a person reads goes through a locale-aware format style, never
  `String(format:)`. The sole exception is a `CalendarDate`'s ISO text, which is for
  files and logs and must stay ASCII. Formatting lives in the shells; the core hands
  them numbers, `CalendarDate`s and `BudgetFigure`s.
- Rules live in the core. A Swift extension in `Packages/SheavesCore` may rename a
  core method or format its result, never decide anything.
- Days are `CalendarDate`, never `Date`. Kimai stores each run as a start and an end,
  sent as UTC instants with a `Z`; a run belongs to the day it began, in the
  user's own time zone (`Account.time_zone`), so turning an instant
  into a day always names a zone.
- Mutations that affect elapsed time must carry the time the user acted. See the
  README's sync section for why.
