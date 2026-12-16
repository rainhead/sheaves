# Sheaves

[![Build](https://github.com/rainhead/sheaves/actions/workflows/build.yml/badge.svg)](https://github.com/rainhead/sheaves/actions/workflows/build.yml)

A time-tracking client for the Mac's menu bar and GNOME's top bar, two native apps
on one Rust core. It keeps its time in a [Kimai](https://www.kimai.org/) server.

It notices when a timer has been running with nobody at the machine and offers to
trim the time — and it knows that being on a call is not being away, so it stays
quiet through Zoom and Meet. Your machines compare notes through Kimai, so work
at one is not taken for an absence at the other. The clock you are on is always
visible in the menu bar or the top bar, a key starts a timer from anywhere, and
nothing blocks on the network: Sheaves shows local state immediately and
reconciles with Kimai afterwards.

<img src="docs/images/menu-bar-live.png" width="396"
  alt="The Sheaves menu bar item — a stop button beside “Online Store - Ph… 1:30” — with
  its panel open beneath: the day between its arrows with the hours logged, a
  budget bar for the running project, a running timer with a stop button, a
  stopped entry with notes and a resume button, a field to find a project, and a
  list of projects — each with a task dropdown and its remaining budget, one of
  them selected and one of them over budget">

## Status

Both apps are in daily use. The GNOME app was built on the Mac app's core
([how, phase by phase](docs/gnome-port.md)) and does what the Mac does: timers
from the top bar, the day in a window, the same questions about time away, the
same edits, budgets, and quick entry from any app. It assumes mains power, and it
has no microphone signal, since nobody takes calls on the machine it was built for. iOS is not built.

It was built for one person's use, which is why it does what it does and no more.
**If this is interesting to you, please get in touch** —
[open an issue](https://github.com/rainhead/sheaves/issues) and say hello. Interest is
also what decides the signing question below: a Developer ID needs the paid Apple
Developer Program membership described under [Building it](#building-it), and paying
for distribution before anyone else wants the app is the wrong order.

## Installing

On GNOME (Ubuntu 26.04), download the newest `.deb` from
[Releases](https://github.com/rainhead/sheaves/releases) and install it:

```sh
sudo apt install ./sheaves_*_amd64.deb
```

On the Mac, download the newest zip from
[Releases](https://github.com/rainhead/sheaves/releases), unpack it, and move
`Sheaves.app` to `/Applications`.

macOS will refuse to open it. Releases are signed *ad-hoc* rather than with a
Developer ID, and Gatekeeper does not accept an ad-hoc signature from the internet —
so it has to be told, once, that this one is wanted:

```sh
xattr -dr com.apple.quarantine /Applications/Sheaves.app
```

An ad-hoc signature also changes with every build, so macOS treats each release as a
different app and asks again for Keychain access to your Kimai token. Both costs go
away with a Developer ID certificate and notarisation, which is a paid membership and
therefore waiting on the paragraph above.

Each download is attested: GitHub records that it was built by this repository's
release workflow at that tag, and `gh attestation verify <file> --repo
rainhead/sheaves` checks it.

## Building it

Both apps need [rustup](https://rustup.rs), which installs the Rust compiler that
[`rust-toolchain.toml`](rust-toolchain.toml) names on first use. The Mac app also
needs Xcode 26 or later, and the GNOME app GTK 4 and libadwaita.

### On the Mac

```sh
brew install xcodegen          # the .xcodeproj is generated, not committed
Scripts/build-xcframework.sh   # the Rust core, built into the Swift package
xcodegen generate
open Sheaves.xcodeproj
```

Xcode does not rebuild the Rust core, so rerun the script after changing anything
under `crates/`. `make build` and `make test` run it for you.

The project signs ad-hoc, so a fresh checkout builds and runs with no Apple
Developer account. The catch is that an ad-hoc signature changes with every build,
so macOS treats each rebuild as a different app and re-prompts for the Keychain item
holding your token. To stop that, copy
[`Config/Local.example.xcconfig`](Config/Local.example.xcconfig) to
`Config/Local.xcconfig` (git-ignored) and fill in your team ID. A **free** Apple ID
is enough — the $99 Developer Program is for distribution, not for running your own
app on your own Mac.

```sh
cargo test                                                  # core logic
swift test --package-path Packages/SheavesCore              # bindings, Keychain, formatting
xcodebuild -project Sheaves.xcodeproj -scheme Sheaves \
  -destination 'platform=macOS' test                        # app logic
```

The core suite is the bulk of it. The app suite exists because the parts that only
compile against AppKit had no tests at all, and that is where the worst bugs turned
up — a shortcut recorder that trapped on every key press, and a missing main menu
that made ⌘V silently do nothing.

### On GNOME

To run it from the checkout instead of the package:

```sh
sudo apt install build-essential pkg-config libgtk-4-dev libadwaita-1-dev   # Ubuntu 26.04
cargo run --release -p sheaves-gnome
cargo test --workspace                           # the core and the GNOME app
```

The running timer shows in the top bar through Ubuntu's AppIndicator extension,
which is on by default there; elsewhere, install that extension. Each launch
installs a desktop entry and icon into `~/.local/share`, pointing at the binary
where it is, so GNOME knows the window and the app grid lists it; that entry
takes the place of the package's, so the app grid opens whichever build ran last. Settings has
switches to start at login and to add the quick entry key to GNOME's keyboard
shortcuts.

### Releases

A release is cut by bumping `MARKETING_VERSION` in [`project.yml`](project.yml)
and pushing a matching `v` tag.
[`Scripts/package-release.sh`](Scripts/package-release.sh) builds and zips the Mac
app, and [the release workflow](.github/workflows/release.yml) runs that same script
after the tests pass — refusing any tag that disagrees with the version the built app
reports. It then builds the GNOME app's `.deb` with
[cargo-deb](https://github.com/kornelski/cargo-deb), configured in
[the GNOME app's `Cargo.toml`](crates/sheaves-gnome/Cargo.toml), versioned by the
tag, and adds it to the same release. Every change builds the `.deb` too, kept as
an artifact of its CI run.

## Connecting to Kimai

Sheaves needs a Kimai server, and an API token for a user on it. Open Sheaves'
settings and enter the server's address, such as `https://kimai.example.com`, and
the token. Create the token in Kimai, under your profile's API section. The token
is kept in the Keychain on the Mac and in the keyring on GNOME, and is sent only
to the server you named.

The server needs the Sheaves plugin,
[`deploy/kimai/plugins/SheavesBundle`](deploy/kimai/plugins/SheavesBundle), which is
PHP. It adds the one request that lets Sheaves send each change exactly once, and
the hidden fields in which the apps keep their notes on a time entry. Both apps
say so when the server has no plugin, and Sheaves keeps your changes until it
has. Sheaves also writes a warning to its log when the server's settings would
make it add or lose time, such as rounding each entry to the minute.
[`deploy/kimai/README.md`](deploy/kimai/README.md) explains how to run a server
with the plugin and the settings Sheaves expects, and
[`docs/kimai-port.md`](docs/kimai-port.md) explains why Sheaves moved to Kimai.

On the Mac, the switch to open Sheaves at login registers the bundle where it sits
right now — move the app and the switch has to go off and on again to point at the
new location. On GNOME, each launch points the login item and the quick entry key
at the binary that is running.

## How it works

A few ideas carry most of the design.

**A day is not a moment.** Kimai records each run of a timer as a start and an end,
both instants, and the day an entry belongs to is the day it began in the user's
time zone. Turning an instant into a day, or a day into an instant, in the wrong
zone puts entries on the wrong day for anyone east or west of wherever the
conversion happened. [`CalendarDate`](crates/sheaves-core/src/calendar_date.rs)
keeps days as days and only becomes an instant against an explicit time zone.

**Time is recorded, not re-measured.** A start or stop that waits in the queue
after a spell offline must not take the moment it finally arrives. Every
[`Mutation`](crates/sheaves-core/src/queue.rs) that affects elapsed time carries
the time the user acted, and Sheaves sends that time as an instant, so an entry is
honest however late the request lands.

**Each change is applied once.** A reply lost on the way back leaves the sender
unable to tell whether its change landed, and sending it again could duplicate
an entry. The Sheaves plugin's endpoint,
[`POST /api/sheaves/changes`](deploy/kimai/plugins/SheavesBundle), takes each
change with an id the queue made up for it and remembers which ids it has
applied, so a retry is recognised and answered without being applied again. A
stop is conditional on the end Sheaves last read, so one that sat offline cannot
set back a stop made on another machine.

**Local state is the truth until a sync succeeds.** Every action — start, stop,
resume, edit — changes [`TimeTracker`](crates/sheaves-core/src/tracker.rs)
first and reaches Kimai second, through a persisted
[`MutationQueue`](crates/sheaves-core/src/queue.rs).
The queue drains in order and stops at the first failure a retry could fix, so a
dropped connection costs nothing; a change Kimai refuses outright is dropped rather
than left to wedge everything behind it. An entry started offline has no Kimai id
yet, which is why [`TrackedEntry`](crates/sheaves-core/src/tracked_entry.rs)
identity is either a server id or a local one, swapped when the create lands. The
queue remembers which account and user filled it: a renewed token for the same person
sends what was waiting, and anyone else is asked before it is discarded, never sent.

**Syncing is event-driven, plus a probe for everyone else's edits.** Every action
syncs on the spot, and opening the panel does too — so a background probe exists
only to catch changes made outside this app, like Kimai's web pages or a phone. Its
cadence follows what the request costs: outside edits land within a minute while
you are working on mains power, an idle machine checks occasionally, a battery
slows both, and Low Power Mode stops the probe entirely. The cadence is
[`probe_interval`](crates/sheaves-core/src/tracker.rs);
the Mac shell answers the power question through
[`PowerSource`](Apps/Mac/Sources/PowerSource.swift).

**The menu bar is a control, not a readout.** The status item shows a stop button
while a timer runs and a play button for 90 minutes after one stops, and
otherwise Sheaves' own glyph, a sheaf of wheat between the plates of an hourglass
([`icons/`](icons)), so the common
action costs one click and opens nothing; clicking the name opens the popover
instead. That is why [`StatusItemController`](Apps/Mac/Sources/StatusItemController.swift)
is hand-rolled AppKit — SwiftUI's `MenuBarExtra` has exactly one behaviour, which is
to open its content on any click. A running timer's glyph is drawn in the accent
colour, the way macOS says a menu bar extra is doing something, and colour is never
the only thing saying it: the three states already have three different symbols.

**Being on a call is not being away.** Idle detection that watches only the
keyboard and mouse interrupts every meeting to ask whether you are still there, and
Harvest's own app, which Sheaves replaced, did exactly that. Sheaves counts the microphone being in use as
presence — while you are muted too, which is the case that decides whether any of
this is worth having — so a call is time at work like any other. It asks whether a
device is running, never what it is carrying, so it needs no microphone entitlement
and prompts for no permission. A locked screen outranks it, and an absence only
speaks for a timer that was running while somebody was here: one started on the web
or a phone is left alone, because this Mac knows nothing about it.
[How Sheaves decides you are here](docs/presence.md) has the measurements and the
limits.

**Two machines agree about when you were away.** Start a timer on the Mac, work at
another machine for two hours, come back, and the Mac alone would offer to trim two
hours of real work. So each instance keeps a day's log of when it saw you, writes
the part since the timer started into the running entry's `sheaves_presence` field
in Kimai, and before asking about an absence reads what the other machines wrote
there. Nothing needs setting up: every machine signed in to the same Kimai user
takes part. A question answered on one machine goes away on the other when that
one next looks at Kimai: within a minute plugged in, five on battery, and at its next sync in
Low Power Mode, which stops the regular checks. A stop reads the entry back before
sending its hours, so a trim made on the other machine is not overwritten. What is
written, and why on the entry, is in [How Sheaves decides you are
here](docs/presence.md#other-machines).

<img src="docs/images/absence-prompt.png" width="440"
  alt="The Sheaves absence prompt: a timer that ran while nobody was here, with
  buttons to trim and keep timing, trim and stop, log the time away against another
  project, or keep it">

**Suggestions are ranked by what you actually do.** A server offers every task on
every project, alphabetically, burying the two or three things you do daily.
Sheaves ranks them by 90 days of your own entries, weighted so the score halves every
three weeks: frequency alone pins a finished project to the top for weeks, recency
alone lets one stray entry outrank a habit.

**A budget appears only if there is one.** A Kimai project may have a time budget, a
money budget, both or neither. Sheaves counts every entry against a time budget, a
running one up to now, and counts what the billable entries earn against a money
budget; a project with both shows its time budget. A project with neither has
nothing to draw, so [`BudgetBar`](Apps/Mac/Sources/BudgetBar.swift) is absent rather
than present and empty.

**A row that looks wrong says so.** Kimai keeps each run of a timer as its own entry,
and the day view adds a day's runs on one project, task and note into one row.
Two machines that recorded the same time while one was offline leave runs that
overlap, and a timer left running leaves a run longer than a day. Sheaves does not
hide either: the row carries a warning mark, and "Fix in Kimai…" opens the edit form
of the run at fault in Kimai's web pages, where it can be shortened or deleted.
The core decides which run
([`TrackedEntry`](crates/sheaves-core/src/tracked_entry.rs)); the apps only show it.

**The UI never waits to draw.** A JSON
[snapshot](crates/sheaves-core/src/snapshot.rs)
of the last known state is restored at launch, so the popover is populated before the
first request returns.

On the Mac, the global hotkey uses Carbon's `RegisterEventHotKey`
([`GlobalHotKey`](Apps/Mac/Sources/GlobalHotKey.swift)) rather than an `NSEvent`
monitor: it needs no Accessibility permission and can actually consume the key. It is
rebindable in Settings, and says so when another app already owns the combination —
Carbon reports that by failing silently, which is worth surfacing. GNOME keeps
global keys in its own settings, so there the key is one of its custom shortcuts,
running `sheaves-gnome --quick-entry`
([`shortcut.rs`](crates/sheaves-gnome/src/shortcut.rs)), which works even before
Sheaves is running.

## Layout

| Path | What lives there |
| --- | --- |
| [`crates/sheaves-core`](crates/sheaves-core) | Everything but the views: the Kimai client, models, the queue, the tracker, presence, and how it is shared between machines. Rust, so both apps share it. |
| [`Packages/SheavesCore`](Packages/SheavesCore) | The core as Swift sees it: the [UniFFI](https://mozilla.github.io/uniffi-rs/) bindings, an `@Observable` wrapper, the Keychain, and formatting. |
| [`Apps/Mac`](Apps/Mac) | The menu bar app: popover, quick-entry panel, settings. |
| [`crates/sheaves-gnome`](crates/sheaves-gnome) | The GNOME app: the running timer in the top bar, the day in a libadwaita window, quick entry. |
| [`icons`](icons) | Sheaves' glyph and app icon, as SVG, for both apps. |
| [`project.yml`](project.yml) | The Mac app's targets and build settings; the `.xcodeproj` is generated from it. |
| [`deploy/kimai`](deploy/kimai) | The Kimai server Sheaves uses, and the Sheaves plugin for it, in PHP. |
| [`Scripts`](Scripts) | Jobs that need more than a line: the Rust core for the Mac, the release package, the documentation images. |
| [`docs`](docs) | Notes too long for here, and the images this file uses. |

## Keyboard

On the Mac:

| | |
| --- | --- |
| ⌃⌥⌘T | Quick entry, from any app (rebindable in Settings) |
| Click ■ / ▶ in the menu bar | Stop or resume, without opening anything |
| ↑ ↓ | Move through the day's entries and the projects, as one list |
| ⏎ | Stop or resume the selected entry, or start the selected project |
| ⌫ | Delete the selected entry, after asking |
| Right-click an entry | Edit its notes or time, move it, delete it, or open it in Kimai to fix an overlap |
| ⌘← ⌘→ | Previous / next day |

On GNOME:

| | |
| --- | --- |
| Ctrl+Alt+Super+T | Quick entry, from any app (switched on in Settings; changed in GNOME's) |
| ↑ ↓, ⏎, Escape | In quick entry: choose a project, start it, close |
| Middle-click the top bar item | Stop or resume, without opening anything |
| ↑ ↓, ⏎ | Move through the day's entries; ⏎ opens the focused one to edit |
| Delete or ⌫ | Delete the focused entry, after asking |
| Alt+← Alt+→, Alt+Home | Previous or next day; back to today |
| Ctrl+N, Ctrl+, | Log time; Settings |
| Escape, Ctrl+Q | Hide the window; quit |

## Licence

MIT. See [LICENSE](LICENSE).
