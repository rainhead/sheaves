# Moving Sheaves from Harvest to Kimai

The plan for replacing Harvest with [Kimai](https://www.kimai.org/), a time
tracker that Peter runs himself on Hostess. Sheaves keeps its apps and its core
and talks to Kimai instead of Harvest. Decided on 2026-12-14. Each phase below is
written as a brief for a separate session, so a session can pick one up without
the conversation that produced this file.

**The deadline is 2027-01-13,** when Peter's Harvest subscription ends. After
that date Harvest's API may refuse his token, so everything in Harvest has to be
copied out before then. The Sheaves apps that talk to Harvest stop working on
that day too.

## Why

Harvest now costs $40 a month, and Peter uses little of it. What he needs from
the replacement:

- **Clients, projects and tasks,** kept up to date. This matters least.
- **Knowing which time has been invoiced.**
- **Billing uninvoiced time,** for a client, either all of it or the part within
  a date range. He emails invoices to clients as PDFs himself, so online payment
  isn't needed. He tracks no expenses.

Sheaves already does the tracking. Harvest does two other things for it: it is
the only server Sheaves has, so the Mac and Hostess sync through it, and it
carries presence, the record of when each machine saw Peter, on the running
entry's `external_reference` ([phase 9 of the GNOME port](gnome-port.md)).
Kimai has to do both.

## Decisions

- **Kimai, run on Hostess and reached only over the tailnet.** Its invoices are
  built from a client's time over a date range, and creating one marks those
  entries as *exported*, Kimai's word for invoiced. It also brings a web UI for
  managing clients and fixing entries.
- **Rejected: a server of Sheaves' own.** A Rust server with SQLite would hold
  the same few tables, and its API could be designed around Sheaves. But it
  would also mean writing invoice PDFs, backups, logins and a web UI, which is
  the product work Sheaves set out to avoid.
- **Rejected: another hosted tracker** such as Clockify or Toggl. Sheaves would
  be rewritten against another vendor's API, and the next price rise would land
  the same way.
- **The PHP is accepted, with a way out.** Kimai is PHP, and one person, Kevin
  Papst, writes nearly all of it. It has shipped every one to three weeks
  through 2026 and is funded by its hosted version. Being reachable only on the
  tailnet removes most of the risk a PHP web app brings. If Kimai is ever
  abandoned, its data is in plain MySQL tables (customers, projects, activities,
  timesheets), and a small server of our own could be written against them.
- **Harvest support is removed, not kept beside Kimai.** Peter is the only user.
  Keeping both would double the client, the models and the tests for no one.
- **Kimai enforces the lock on invoiced time, through two logins.** Kimai
  refuses to change an exported entry unless the user's role holds
  `edit_exported_timesheet`, and only the admin roles do
  (`config/packages/kimai.yaml` in Kimai). So Sheaves signs in as an ordinary
  user that Peter tracks time with, and Peter invoices from a separate admin
  login. The core only shows the lock. Kimai's locked periods stay switched off,
  since the API can't report them.
- **Rounding off, overlaps allowed.** Kimai's rounding must be off (start and
  end both 0) before anything is imported, and its setting that allows
  overlapping entries must never be turned off. See the trial and the design
  question.

## What the trial found

A throwaway Kimai 2.75.0 ran in Docker on Hostess on 2026-12-14 and was driven
through its API with made-up data.

- **Timers fit the queue.** Creating an entry with a `begin` in the past is
  accepted, and stopping one by setting `end` to an explicit time works. So
  each change can still carry the time Peter acted, however late it reaches the
  server. Kimai stores real start and end times, which removes the reason for
  Harvest's workaround: Sheaves no longer has to send hours so that Harvest
  won't count from when the request arrives.
- **Starting a timer stops the one that is running,** as in Harvest.
- **Resuming is different.** Harvest restarts the same entry and adds to its
  hours. Kimai's `PATCH /api/timesheets/{id}/restart` creates a *new* entry
  (optionally copying the old one's fields, and with an optional `begin`).
  This is the main design question; see below.
- **Presence needs a plugin.** The API writes only custom fields that a plugin
  has registered. A 20-line plugin that registers a field named
  `sheaves_presence`, through `TimesheetMetaDefinitionEvent`, worked. The field
  must be marked *visible*: a hidden field is saved, but the API leaves it out of
  every response. It is still kept out of the edit form. The field is a text
  column of up to 64 KB. It can't be sent with a create or an edit, since the
  API's form drops custom fields; it is written with its own
  `PATCH /api/timesheets/{id}/meta`, as presence was written to Harvest.
- **Times have no offset.** The API takes and returns wall-clock times in the
  Kimai user's time zone, and an entry's day is the day of its start. So the
  client converts to Kimai's zone, not the machine's, and Sheaves no longer
  chooses an entry's day directly.
- **Invoicing works.** `GET /api/timesheets?exported=0` lists time that hasn't
  been invoiced, and takes a customer and a date range. Creating an invoice made
  a PDF from Kimai's stock template and marked its entries as exported.
  Invoices can't be created through the API, only in the web UI or with
  `bin/console kimai:invoice:create`. That's fine: Sheaves never creates them.
- **Kimai rounds times by default.** The trial's start was rounded down and its
  end up to the minute, on every save of a stopped entry. With one entry per run
  that adds up to two minutes a resume, and Harvest's hours (multiples of 36
  seconds) would no longer match after the import. So rounding goes off.
- **Set-up traps.** `TRUSTED_HOSTS` separates host names with `|`, not commas;
  with commas, every request fails with 400 "Untrusted Host". A fresh install
  has no invoice template, so invoicing does nothing until one is made. API
  tokens are sent as `Authorization: Bearer`.

## The design question: a row of the day versus a run

In Harvest, a time entry is a day's total for one project, task and note.
Resuming reopens the entry, and its hours grow. The day view shows one row per
entry, and editing a row's hours sets that total.

In Kimai, an entry is one run with a start and an end. Resuming creates another
entry. A day where Peter returned to the same task three times holds three
entries.

The decision is to keep both models, each where it belongs:

- **The queue syncs Kimai entries one for one.** The local ids that are swapped
  for server ids, the stop that rereads the entry first, and presence all work
  on single entries, as they do now. The queue knows nothing about rows.
- **The tracker groups entries into rows,** in the core, not in the apps:
  there are two apps, and rules live in the core. Entries that share a day,
  project, task and note make one row. Resume, the check in `start()` for a row
  that already exists, the lock, and delete all act on a row, and the tracker
  turns each row action into changes to single entries: resume creates a new
  entry; editing the note or moving the row updates every entry in it;
  deleting the row deletes them all; editing the total lengthens or shortens
  the latest entry, or moves its start while it is running.
- **A resume is a `Create`, and `Restart` goes.** Kimai's restart endpoint
  makes a new entry every time it is called, so a retry after a lost reply
  would make two. With `copy=all` it would also copy the old run's presence
  onto the new timer. A plain create with an explicit `begin` uses the queue's
  existing handling of local ids and earlier attempts.

This was reviewed by a Fable on 2026-12-14. Its findings that change the design
are in this file; the questions it raised are in phase 3.

The alternatives:

- **Show every run as its own row.** This is the simplest code, but it changes
  the day view Peter uses every day into a log, and editing a total no longer
  makes sense.
- **Keep one entry per row and stretch it on resume,** recording the gaps as
  Kimai's break time. This is workable, since Kimai allows overlapping entries
  by default and has a break column, but it makes the start and end times
  fiction.

## Phases

Each phase is one pull request, reviewed with the CodeRabbit CLI before pushing,
and each updates `CLAUDE.md` and the README where it changes a command or a
concept. Phases 0 and 1 have nothing to merge into Sheaves' code except
`deploy/kimai/`, and they come first because the deadline binds them.

| Phase | What | Finish by |
| --- | --- | --- |
| 0 | Copy everything out of Harvest | 2026-12-18 |
| 1 | Kimai on Hostess, for real | 2026-12-18 |
| 2 | Import the history into Kimai | 2026-12-23 |
| 3 | Settle the design, with the Fable review | 2026-12-21 |
| 4 | Port the core | 2027-01-04 |
| 5 | The apps, docs and a release | 2027-01-06 |
| 6 | Switch over | 2027-01-08 |

If the port isn't ready by 2027-01-13, Peter tracks time in Kimai's web UI until
it is. Phases 0 to 2 must be done by then in any case.

### Phase 0: copy everything out of Harvest (Hostess, a day)

Read `~/dev/workbench/practices/secrets.md` first: the script needs Peter's
Harvest token, which should be read from a curl config file
(`~/.config/harvest/curlrc`) and never printed.

Write a script that pages through every endpoint of Harvest's v2 API that holds
Peter's data, and saves each response's raw JSON unchanged: the user and
company, clients, contacts, projects, tasks, task and user assignments (they
hold the hourly rates), time entries, invoices with their line items, invoice
messages and payments, and estimates if there are any. Use Harvest's
pagination cursors, not page numbers. Also save each invoice's PDF if the API
offers a way to get one; if it doesn't, export them from the web UI by hand.
Peter can download Harvest's own CSV exports from the web UI as a second copy.

The archive is private: keep it out of this public repo. Put it in a folder
that `hostess-backup` already covers, or add one to it, and check that the
next nightly backup contains it. Record the totals the import must reproduce:
hours and amount per client per month, and the total of time not yet invoiced.

The script is worth keeping in the repo (`Scripts/harvest-archive.sh` or
similar) without the data, because phase 6 runs it again for the last days.

**Done on 2026-12-14.** [`Scripts/harvest-archive.py`](../Scripts/harvest-archive.py)
reads the account id and token from the keyring entry the GNOME app keeps, so no
separate token file was needed. The first archive is in
`~/harvest-archive/2026-12-14` on Hostess. It holds 428 time entries from January
2025 on, 3 clients, 3 projects, 8 tasks, and 19 invoices (numbered up to 21) with
every PDF. No entry has a start or end time. Each invoice has one line per task for
the period, not one per entry, which Kimai's invoice template should copy.
`totals.json` holds the figures the import must reproduce.

### Phase 1: Kimai on Hostess (Hostess, a day)

Make `deploy/kimai/` in this repo: a `compose.yml` that pins the Kimai and
MySQL images to exact versions, the plugin's source, and a README on how to run,
upgrade and restore it. Passwords go in a git-ignored `.env`.

- Keep the data under `/home/rainhead/kimai`. Add a `mysqldump` that runs
  before each nightly `hostess-backup` run, and add the dump's folder to the
  backup. Restore the dump into a scratch database once to prove it works.
- Bind Kimai to localhost and reach it over the tailnet with
  `tailscale serve --bg --https=<port> http://127.0.0.1:<port>`, never
  `tailscale funnel`. Kimai likely won't run under a path prefix, hence a port
  of its own. Set `TRUSTED_HOSTS` to the tailnet name, separated with `|`.
- Write the plugin properly (`SheavesBundle`, registering `sheaves_presence`,
  visible but not in the form) and check that it loads after an upgrade.
  Phase 2 may want a second field, `harvest_id`, on entries.
- Create two users: an ordinary one that Sheaves signs in as and tracks time
  with, in `America/Los_Angeles` with Peter's first weekday and weekly hours,
  and an admin for invoicing and settings. Check that the ordinary user can read
  project budgets. Make the invoice template with Peter's name, address and
  payment details. Kimai's invoice numbers are set in phase 6, not here.
- Turn rounding off (start and end both 0) before phase 2 imports anything.
  Leave overlapping entries allowed and locked periods off.

**Running since 2026-12-14,** at `https://hostess.tail5d2e45.ts.net:8447`.
[`deploy/kimai/README.md`](../deploy/kimai/README.md) covers how it runs and how
to upgrade it. Decisions made on the way:

- The plugin and the settings are built into an image of our own, from Kimai's
  pinned by tag and digest, so an upgrade is a change to one file. Kimai's
  `/opt/kimai/var` is a Docker volume, and `kimai up` renews it on every start,
  so a rebuilt plugin is never hidden behind the last container's copy.
- The settings are in `config/packages/local.yaml`, which Kimai loads after its
  own, rather than in the database, so they are in the repo.
- The database is in a Docker volume, backed up as a dump. Only Kimai's
  `var/data` (invoices it writes, its app secret) is a folder in `~/kimai`, and
  Kimai runs as Peter's user so that he owns it.
- The plugin also registers `harvest_id`, for phase 2.
- The invoice template, "One line per task", groups by task (Kimai's `activity`
  calculator) and is due on receipt, as the Harvest invoices were.
- A dump restores: `kimai check-dump` loaded one into a throwaway MySQL. The
  nightly dump is taken by `hostess-backup`, whose source is in
  `~/dev/workbench` (`hostess/backup/hostess-backup`); a run that can't take it
  fails, so the morning check reports it.
- Tailnet port 8447 and local port 8010, the next free ones on 2026-12-14.
- Review fixes, the same day: Kimai keeps uploaded invoice and export templates
  in `var/invoices` and `var/export`, which `kimai up` would have wiped, so both
  are folders in `~/kimai` too. Kimai's network has a fixed address range, so
  that only its gateway is trusted as a proxy. `kimai down -v`, which would
  delete the database, is refused.

### Phase 2: import the history (Hostess, two days)

Import from the phase 0 archive, not from Harvest itself, so the import can be
run again after the subscription ends and tested against a scratch Kimai.

- Harvest clients become Kimai customers, projects become projects, with their
  budgets, and tasks become activities. Harvest sets hourly rates on projects,
  tasks or users. Kimai sets them on customers, projects, activities or users.
  Map each rate Peter actually uses, and check the amounts, not only the hours.
- Each Harvest time entry becomes one Kimai entry. Check the archived company
  record's `wants_timestamp_timers`: unless it is true, entries have only hours,
  and no start or end time. Give them a start that keeps them on the right day
  (for example, line each day's entries up from 09:00 local time) and an end
  that gives the right duration. Only the day and the duration matter for
  billing.
- An entry Harvest marks as billed (`is_billed`) is marked exported in Kimai.
  Harvest's invoices themselves aren't imported, because Kimai's API can't
  create invoices. The archive keeps them.
- Set each entry's rate from Harvest's, rather than letting Kimai apply today's
  rate, in case rates changed over the years.
- Store each entry's Harvest id on it, and make the import update what it
  imported before: a second run changes the invoiced flag, hours and notes of
  entries that changed in Harvest, and removes entries deleted there.
  Otherwise time invoiced in Harvest after the first run, such as December's,
  would still show as uninvoiced in Kimai and could be billed twice. Phase 6
  depends on this.

The import is right when Kimai's totals match the ones phase 0 recorded: hours
and amount per client per month, and time not yet invoiced.

**Done on 2026-12-14.** [`Scripts/kimai-import.py`](../Scripts/kimai-import.py)
imported all 428 entries, and Kimai's totals matched the archive's for every
client and month. Kimai's own list of uninvoiced time matched Harvest's: 13 entries,
35.62 hours, $5,318. A run against an altered copy of the archive (one entry newly
invoiced, one edited, one deleted, one added) made exactly those four changes, and
a run with nothing new writes no timesheets. Found on the way:

- Kimai won't attach time to a hidden project, customer or activity, and
  Orcasound is archived in Harvest. Each run shows what Harvest had archived
  while it writes, and hides it again afterwards, even if writing fails.
- Kimai's list of timesheets leaves out each entry's hourly rate, so the import
  compares the amount instead.
- The API takes a customer's address in separate lines. None of Peter's clients
  has one in Harvest, so none is copied.
- Harvest's rates were one per project ($125 for Beeline, $150 for Beam Reach's
  projects), so each Kimai project carries that rate. The import stops on a
  project billed by task or by person, which Peter doesn't have.

Changed after a Fable review of the code, the same day:

- **Once Kimai has issued an invoice, the import refuses to run** (unless told
  to), and it never marks time invoiced in Kimai as uninvoiced. Without this, a
  run after the switch would have put back Harvest's view of time invoiced in
  Kimai since, and it could have been billed twice.
- **An incomplete archive stops the import before it writes anything.** The
  archive script now fails when an endpoint it needs can't be read, returns
  fewer records than Harvest said it holds, or an invoice's PDF, messages or
  payments are missing, and it refuses a folder that isn't empty. The import
  checks the archive's count against Harvest's, and stops rather than delete more
  than five timesheets unless told to. Before, a refused endpoint gave an empty
  archive, the import deleted everything, and both totals came to zero, so the
  check passed.
- **The totals check counts only imported timesheets,** so time tracked in Kimai
  doesn't make it fail.
- **Clients, projects and tasks are matched by their Harvest id,** kept in
  Kimai's `number` field, so a rename in Harvest doesn't make a second record.
- **The import checks that the admin's time zone is the user's,** since times
  are sent as wall-clock times.
- **Imported timesheets are tagged "harvest"** in the request that makes them,
  because the Harvest id can only be written after. A run cut short between the
  two leaves a tagged timesheet, which the next run adopts; one without the tag
  is never taken for imported time. The tag is hidden, so Kimai doesn't offer it
  for time tracked there. (Found by CodeRabbit, with the smaller fixes listed in
  the commit.)
- **Kimai can't show time billed without time entries.** Invoice 14 (July 2026,
  $5,697) has two lines typed in by hand, 2.5 and 5.5 hours of Acartia
  maintenance for April and May, with no entries behind them. Kimai has the
  entries only, so it shows $1,200 less invoiced than was billed. The archive's
  `totals.json` now lists such invoices.

### Phase 3: settle the design (either machine; Fable review)

Write down, in this file, how each of Sheaves' changes maps onto Kimai's API.
The changes are in `crates/sheaves-core/src/queue.rs` (`Mutation`): `Create`,
`Stop`, `Restart`, `Update`, `Adjust` and `Delete`. Also settle the questions
below. Then have a Fable review the plan and the mapping before any code.

- What each row action does when the entries in a row disagree, for example
  after an edit in the web UI, and when Kimai refuses the change for one entry
  of several. The queue drops a change the server refuses, so a note edit
  refused for one entry would split the row.
- What `Stop`'s reread of the entry becomes. A stop is now `PATCH end`, which
  doesn't conflict with a trim that moved `begin`, so only an entry already
  ended or deleted needs the read. One case needs a rule: trimming on one
  machine ends entry A and creates entry B, and a stop queued on the other
  machine then finds A already ended while B keeps running. Proposed: when the
  entry has already ended, the stop stops a running entry in the same row that
  began before the user's stop.
- With `Restart` gone, the path that reopens a create still in the queue
  (`amend_create(local, None)` in the tracker) goes too, because one Kimai entry
  can't hold a gap. The queue's search for an earlier attempt of a create should
  match on the exact `begin`, now that a day can hold many entries with the same
  project, task and note.
- Which day an entry lands on. Kimai takes the day from the start time, in the
  Kimai user's time zone. Logging hours for another day (`log_time` sends "now
  minus the hours, to now") needs a rule for where it places the entry, and the
  repeated hour when clocks go back needs one too.
- What shortening a row below the length of its latest entry does, and how
  `Adjust` becomes a `PATCH begin`, which can be repeated safely.
- Presence needs no reading across entries: it covers only the current run and
  is cleared on stop, which one entry per run already matches.
- How changes still queued for Harvest at switchover are handled. The queue
  already records which account filled it, and asks before discarding changes
  for another account; it must not try to send them to Kimai.
- What replaces Harvest's account settings (`HarvestCompany`): the first
  weekday, the time format, and the weekly capacity come from Kimai's user
  preferences.
- How project budgets (`budget.rs`) map onto Kimai's `budget`, `timeBudget` and
  `budgetType`.

#### The design, proposed on 2026-12-14 and revised after review

A Fable reviewed the first draft the same day. It found that the rule for a
create that lands late could lose hours, that a stop could leave a timer running
in three different ways, that the advice on time zones was wrong, and that the
ordinary user can't read budgets or weekly hours. This is the revised design;
the review's points are answered where they apply.

In Kimai each entry is one run of a timer, and has a start and an end. Below,
*entry* means a Kimai timesheet and *row* means what the day view shows: the
day's entries for one project, task and note, added together.

**Entries and rows.**

- The queue, the local ids that are swapped for server ids, and presence deal in
  entries. The queue also knows which row an entry belongs to, by its project,
  task and note but not its day, because a stop has to find the run that
  replaced the one it meant (see below).
- The tracker keeps the day's entries and builds the rows from them with a pure
  function. `TrackedEntry`, the record both apps show, becomes the row. Its new
  `runs` field lists the row's entries, oldest first. Its `id` is the id of its
  oldest entry. Its `banked_hours` is the length of its finished entries. Its
  `timer_started_at` is the start of its running entry, if it has one.
- Entries belong to the same row when they share the day, project, task, note
  *and invoiced state*. An invoiced entry and a new one with the same note are
  two rows, so an action on a row never touches entries Kimai would refuse to
  change. A row is locked when its entries are invoiced.
- An entry's day is the day of its start in the Kimai user's time zone. Kimai's
  list filters on the start at both ends, so that is the day it reports. A run
  that crosses midnight stays on the day it started, as a Harvest timer did.
  "Today" is today in the Kimai user's zone, not the machine's.

**The changes the queue sends.** `Restart` and `Adjust` go. Each remaining
change names one entry.

| Change | Kimai request | Notes |
| --- | --- | --- |
| `Create { local, target, notes, begin, end }` | `POST /api/timesheets` with `begin`, and `end` unless the timer is running, and the header `X-Sheaves-Create-Id: <local>` | No `spent_date`: Kimai takes the day from `begin`. A running create reads the running entry first; see below. |
| `Stop { id, ended_at }` | `PATCH /api/timesheets/{id}` with `end` | Reads the entry first; see below. |
| `Update { id, notes, target, begin, end }` | `PATCH /api/timesheets/{id}` with whichever are set | Moving the start of a running entry replaces `Adjust`. Sending it twice does no harm. |
| `Delete { id }` | `DELETE /api/timesheets/{id}` | |
| (presence) | `PATCH /api/timesheets/{id}/meta` with `sheaves_presence` | Written on the running entry, as now. Cleared when the entry stops. |

Kimai answers a form it refuses with 400 and an invoiced entry with 403; both
are refusals, which the queue drops as it drops Harvest's. A hidden project
refuses every change to a running entry on it.

Tried on the server on 2026-12-14, with entries made and deleted on the admin
account: a create may begin in the past, a running entry's start can be moved
with `PATCH`, and sending the same `PATCH end` twice leaves the entry as the
first one did.

**Times are sent as instants, with their offset** (`2026-11-01T01:30:00-08:00`),
never as wall-clock text. Responses carry an offset too. Wall-clock text is
read in the entry's own stored zone, and in the hour that repeats when clocks
go back it can put an end before its begin, which Kimai refuses: the stop would
be discarded and the timer would run on. An offset of the user's own zone was
accepted on 2026-12-14; phase 4 starts by trying `Z` and an offset across the
change of clocks. Only the list's `begin` and `end` query parameters take
wall-clock text. Kimai keeps whole seconds and drops fractions.

**What each row action becomes.**

- **Start** on a target and note that already have a row today resumes that
  row, as it does now. Otherwise it creates an entry from now. Both land on
  today, whatever day is shown: in Kimai the day is the start's day, so
  resuming yesterday's row makes a new row today. (Today, resuming yesterday's
  entry adds to yesterday.)
- **Resume** creates a new entry from now, with the row's project, task and
  note. Kimai's restart endpoint isn't used: calling it twice makes two
  entries, and with `copy=all` it copies the old run's presence onto the new
  timer.
- **Stop** stops the row's running entry. If that entry's create is still
  queued, the stop is folded into it as an end, as now. `amend_create` can only
  ever add an end: reopening a queued create would need one entry to hold a gap.
- **Switching** to another row queues the stop of the running entry before the
  new create, as now. Kimai's own stop of the running entry, when another is
  created, uses the server's clock, so it must never be the one that counts.
- **Editing the note, or moving the row** to another project or task, sends one
  `Update` per entry in the row. If Kimai refuses one of them (it was deleted,
  say), the others still land, and the next sync shows the row split. That is
  what the server holds. An edit made offline also misses a run another machine
  added meanwhile, which splits the row the same way. A note edited to match
  another row merges the two.
- **Editing a row's total** changes only its latest entry. For a stopped row
  its end moves; for a running row its start moves, so the row adds up to the
  new total now. The row can't be made shorter than its older entries: the
  latest entry stops at zero length, and the day view shows the total that
  resulted. Older runs are removed only by deleting them. A start that would
  move before midnight stops at midnight, and the rest is logged as a finished
  entry from midnight, so the row stays on today.
- **Deleting a row** deletes each of its entries.
- **Logging time without a timer.** For today, the entry ends now and starts
  that many hours earlier, but not before midnight; if that isn't long enough,
  it starts at midnight and ends that many hours later. For another day, it
  starts where that day's last entry ends, or at 09:00 when the day is empty,
  but never after 23:59:59 of that day: Kimai files an entry under the day it
  starts, and the last entry can run past midnight.
  Overlapping entries are allowed, and so are entries that end in the future.
- **Trimming an absence and carrying on** stops the running entry at the moment
  the user left and creates a new one from the moment they came back. Across
  midnight this is now right, not wrong: the new entry lands on the day it
  starts. So the guard in `TrimAndLog`, which stops a timer from an earlier
  day instead of carrying on, goes. **Trimming and stopping** stops it at the
  moment they left. **Trimming and logging the absence elsewhere** also creates
  an entry for the absence with its real start and end. Harvest could only
  record its length.

**Changes made on two machines while one was offline.** Neither Harvest nor
Kimai lets a client make a change conditional on nobody having changed the
entry since it last read it, so a machine back online replays what the user did
against a server that may have moved on. Two reviews of this design each found
a new order of events that a rule based on guessing got wrong, and the Harvest
code has the same holes. (Under Harvest, the Mac resuming offline at 09:00,
then a resume and stop on Hostess from 11:00 to 11:30, ends with the half hour
overwritten and a timer running that Peter stopped.) So the design takes the
Harvest code's level of care, adds one rule for the hazard Kimai adds, and
shows what's left for Peter to fix, rather than guess further. Kimai keeps
each run as its own entry, so a conflict that Harvest hid as a wrong total
shows up here as two entries that overlap.

The exact fix is compare-and-swap through the Sheaves plugin: creates that land
at most once, edits that apply only to the version they read, and switching
timers in one step. It is [issue #69](https://github.com/rainhead/sheaves/issues/69),
for after the switch.

**A running create reads the running entry first.** Kimai stops any running
entry when it receives a running create, at the server's clock. (Tried on the
server on 2026-12-14: an entry begun ten minutes ago, created while another
ran, stopped the other at the server's "now", and the two overlapped by ten
minutes.) So every running create first reads `GET /api/timesheets/active`:

- An entry that began before this create's start is ended at this create's
  start with `PATCH end`, which is when the user switched.
- If an entry began after this create's start, someone started it later, and
  the later start wins. This create is posted already ended, at that entry's
  start. Kimai stops nothing for a create that has ended.
- Otherwise the create is posted running. A run that another machine started
  and ended meanwhile is not looked for; it shows as an overlap.

**Accepted until #69.** The read and the post are two requests. If another
machine starts a timer between them, this create stops it at the server's
clock, though Peter expects it to keep running; the day view shows the
overlap, and he restarts it. Two machines starting timers in the same second
meet neither rule above, and the create stops the other timer the same way.
Both need a timer started on each machine within moments, which one person
rarely does.

**A create sent before, whose fate is unknown.** Each create carries the
local id the app made for it, in a request header (`X-Sheaves-Create-Id`). The
Sheaves plugin saves it on the new entry, in a hidden custom field
(`sheaves_create_id`), inside the same database transaction as the create, so
an entry never exists without it. Before posting again, the queue lists the
user's entries from the day before the create's start to the day after, and
adopts the one carrying its id. This finds the entry even if another machine
has since moved it to another task or changed its note or times, and it can't
adopt someone else's entry. It doesn't stop a create from landing twice if two
attempts are both in flight; that guarantee is part of
[issue #69](https://github.com/rainhead/sheaves/issues/69). A local id whose
create was posted ended, or adopted, resolves to that entry like any other.

**A stop reads the entry before it ends it,** as the Harvest code reads the
entry back (`StoppedRun::hours_against`). It takes the row from the entry it
reads, not from what the queue remembers, since the note may have changed.

- Still running, and begun before the user pressed stop: the stop sets its end.
- Still running, but begun after the stop. Within two minutes, the clocks
  disagree, and the stop ends it at its start. Later than that, someone changed
  it after the user pressed stop, and the later action wins: the stop is
  dropped.
- Ended at the end this queue itself wrote, whether by this stop's earlier
  attempt or by posting the create already ended: the stop sets the end to its
  own time if that is earlier, and is otherwise done.
- Invoiced: dropped. Its time is billed, and a newer run with the same note is
  another row.
- Ended at any other moment: someone else ended it. A trim on another machine
  ends the entry and starts a new one in the same row, so the stop reads the
  running entry. If one is running in the entry's row (project, task and note,
  on any day, and not invoiced) and began before the user pressed stop, the stop ends that one
  instead, at the stop's time. If it began up to two minutes after the stop,
  the clocks disagree, and the stop ends it at its start. Otherwise the other
  machine's stop stands.
- Deleted: dropped.

A stop folds into its create while the create is unsent, whatever else is
queued behind it: with times rather than totals, the Harvest reason for
refusing is gone. `StoppedRun` holds the moment the user pressed stop and the
end it sent, if it has been sent.

**Overlaps are shown.** The day view marks a timer's entry that overlaps
another of Peter's timer entries, so he can fix it with a click: keep one,
or cut the other at the first's end. Time logged without a timer carries the
hidden tag `logged`, and isn't counted, because logging an hour of a meeting
while a timer ran is ordinary. Nothing here deletes or shortens an entry on
its own. A run can cross midnight, so the check reads entries from the start of
the day before the one shown, not only the day's own. A run longer than a day
is marked on its own, as a timer most likely left running by mistake, so an
overlap it causes further back is still seen.

**Presence.** Unchanged in kind. The board is the running entry's
`sheaves_presence` field instead of Harvest's `external_reference`, read with
`GET /api/timesheets/active` and written with `PATCH .../meta`. A resume makes a
new entry, so the board starts empty for each run, which is what it already
assumes: it covers only the run since the timer started.

**Reading the day.** `GET /api/timesheets?user=<id>&begin=<day 00:00>&end=<day
23:59:59>&size=<enough>` (the default is 50 a page, newest first), plus
`GET /api/timesheets/active`, as now. Custom fields come without `full=true`,
which would turn `project` and `activity` from ids into objects; `/active`
always returns objects. The user is `GET /api/users/me`.

**Permissions the server must grant.** Kimai's ordinary user role can't see a
project's budget (`budget_project`, `time_project`), the money a timesheet
earns (`view_rate_own_timesheet`), or the weekly hours in the preferences
(`contract_other_profile`, which is what Kimai's check named `contract`
asks for). Peter is the only user, so `local.yaml` grants these to `ROLE_USER`;
lists under `kimai.permissions.roles` there are added to Kimai's own. Without
them the API leaves the fields out, and nothing fails. A permission name Kimai
doesn't know is accepted silently too, so phase 4 checks each one through the
API as `peter`.

**Settings to pin in `local.yaml`,** which Kimai's defaults already allow but
which the design depends on: entries that end in the future, entries of zero
length, one running entry at a time (`active_entries.hard_limit: 1`), no limit
on how long a timer may run, and time past a project's budget
(`allow_overbooking_budget`; without it, ending a timer on a project over
budget is refused, and the stop would be discarded). Kimai's settings page
overrides the file: every value saved there goes into the
`kimai2_configuration` table and wins, and saved role permissions win the same
way. So the README says not to change these on the settings page, and the core
reads `GET /api/config/timesheet` at sign-in and warns when the hard limit,
future times or overlapping differ from what it needs.

**Settings.** The first weekday comes from the user's `first_weekday`
preference, and the weekly capacity from the `work_monday` to `work_sunday`
preferences, in seconds, added together. Kimai has no account-wide time
format. Sheaves shows hours and minutes, as Peter's Harvest account did.

**Budgets.** A project's `budget` is money and its `timeBudget` is seconds, and
`budgetType: "month"` makes either one monthly. Kimai's API doesn't report how
much of a budget is spent, so the tracker adds up the project's entries for the
month, or for all time, from `GET /api/timesheets?project=<id>`. At Peter's
volume that is one or two pages.

**The connection.** Signing in takes the server's address and an API token.
The queue's owner becomes the server's address and the user id. The queue,
the saved snapshot and the record of resolved ids are stored in files with new
names, so the Harvest era's files are never read as Kimai's. Harvest and Kimai
ids are both integers, and one read as the other would name the wrong entry.
Phase 6 drains the Harvest queue first, and the old files are then deleted.

**The alternative, considered again.** The review named one simpler mapping:
one entry per row, with pauses kept in Kimai's break field. It would keep most
of today's tested logic. It was rejected again because its start and end times
would be fiction, and reopening an entry by clearing its end skips Kimai's stop
of the other timer, so two would run.

**Left for phase 4,** with no design change needed:

- A row's id changes when its oldest entry is deleted or invoiced, and the apps
  hold rows by id. So the tracker remembers, from one refresh to the next,
  which row each entry belonged to. An id whose entry has gone, or has been
  invoiced since, resolves to the row the rest of its entries are in now,
  which isn't invoiced; an id of an entry that was always in an invoiced row
  resolves to that locked row, and the action is refused there.
- How the tracker learns that its create was posted already ended, so the
  machine stops showing a running timer and stops writing presence.
- `/active` returns a list; with the hard limit at 1 it holds one entry at
  most, and the core should log anything else.
- Which midnight clamps a typed total when the running entry began yesterday,
  and which entry is the latest when two share a start.
- Budgets: a running entry reports 0 for its length and rate, a page holds at
  most 500 entries (the largest project has 335 now), and whether time that
  isn't billable counts against a money budget.
- Whether `PATCH .../meta` accepts an empty value to clear presence.
- A row's `is_billable`, `updated_at` and `is_pending` when its entries differ.
- `log_time` for a day the tracker hasn't loaded must read that day first, to
  find where its last entry ends.

**Removed with Harvest:** `StoppedRun::hours_against`, `storable_hours`,
`Restart`, `Adjust`, `external_reference`, `wants_timestamp_timers` and the
midnight guard in `TrimAndLog`.

### Phase 4: port the core (either machine, several days; Opus)

Replace `client.rs` and `models.rs` with a client for Kimai's API, and rework
the queue, the tracker and the presence board (`peers/board.rs`) as phase 3
decided. Signing in takes a server address and an API token, not an account id
and a token. The Sheaves plugin gains the `sheaves_create_id` field and
saves the create's header into it, and `local.yaml` gains the permissions and
pinned settings phase 3 lists. Locking comes from `exported`. Harvest's and Kimai's ids are both
integers, so the saved snapshot and the queue's record of resolved ids must be
discarded at the switch, not only the changes still waiting. Rebuild the demo
account and the test fixtures from real responses recorded
from a scratch Kimai, not written by hand. Keep the existing tests' intent: they
are the specification of how the tracker behaves.

This phase changes the data model and the sync, so it gets a Fable review of
the code alongside CodeRabbit's.

If time runs short, ship grouping for display, start, stop, resume and delete
first, and leave absence trims for after the switch, telling Peter to trim in
Kimai's web UI meanwhile.

#### What phase 4 did, on 2026-12-15

All of it shipped, absence trims included.

**Tests run against a Kimai held in memory** (`crates/sheaves-core/src/fake_kimai.rs`),
not against recorded responses. The sync is correct only if it suits how the
server behaves, not only what it answers: Kimai ends the running entry at its
own clock when another starts, refuses an end before its start, and refuses
changes to an invoiced entry. A list of recorded answers can't do any of that,
and two machines can't share one. The fake copies Kimai 2.75 where Sheaves
depends on it, and can drop a connection, lose a reply after saving, or refuse
a request. The client's own tests (`kimai/tests.rs`) still read responses
recorded from the test server. The demo account is the same fake, filled with
entries made relative to now, so in the demo starting and stopping timers works.

**Server changes.** The Sheaves plugin saves the create id
(`CreateIdSubscriber.php`); `local.yaml` gains the pinned settings and the four
permissions. Each was checked through the API as `peter`. An empty value sent
to `PATCH .../meta` is stored as empty text, which the client reads as no
value, so that is how presence is cleared. Times with `Z` and with an offset
are both read correctly across the change of clocks.

**The questions phase 3 left open:**

- *A row whose id changes.* The tracker finds the row an app names by its own
  id first, then by any of the ids in the `runs` the app's copy lists, with
  local ids mapped to the server ids they earned, among rows in the same
  invoiced state.
- *A create posted already ended.* Every drain is followed by a refresh, which
  shows the entry as the server holds it, so the running timer goes from the
  screen and presence stops writing to it. Nothing else was needed.
- *More than one running entry.* Logged as a warning; presence uses the first.
  Sheaves also reads `GET /api/config/timesheet` at sign-in and logs a warning
  when the server allows more than one running entry, refuses times in the
  future, or refuses overlapping entries. The apps don't show these yet.
- *Typed totals.* A start moved earlier is clamped at the midnight of the
  row's own day. A start moved later can cross into today: a timer running
  since 22:00 yesterday, set at 09:00 to two hours, now runs from 07:00, and
  its row moves to today, because that is when the time it holds fell. The
  latest run is the one that began last; of two that began together, the one
  still running.
- *Budgets.* A time budget counts every entry, a running one up to now. A money
  budget counts what the billable entries earn (`rate`). A project with both
  shows its time budget. A page holds 500 entries and the client follows the
  pages.
- *A row whose runs differ.* It is billable if any run is, pending if any run
  is, and its time of last change is its latest run's.
- *Logging time on a day that isn't loaded.* The day is read first. Offline,
  the entry starts at nine; it carries the `logged` tag, so an overlap isn't
  marked.
- *Starting on a target.* Without a note, start carries on the latest row today
  on that target whatever its note, as in the Harvest code; with a note, only a
  row with the same note.

**What the first reviews changed.** CodeRabbit and a Fable review of the code
found no way for a create to land twice or for a change to reach the wrong
account, and a set of narrower faults, all fixed:

- The queue records what each attempt sent before sending it: the end a create
  was posted with, and the run a stop ended, which can be another run of the
  row than the one the stop names. A retry after a lost reply recognises both.
- A running create that the user deleted before it was sent is never posted;
  one they stopped is posted already ended. Neither ends another machine's
  timer for time the user took back, as a stop folded into the create already
  didn't.
- A stop whose read-back fails waits for the next drain, rather than being
  thrown away. Logged time is posted without its tag if the tag can't be made.
- An app's copy of a row is matched by its day, target and note as well as its
  ids, so a delete can't reach runs that moved to another row since.
- A sync keeps the local copy of runs with changes still queued, so a timer
  started while the list was being fetched doesn't vanish until the next sync.
- An absence trimmed and logged is queued in one step.
- The account (time zone, first weekday, weekly hours) is read again every ten
  minutes with the projects, not only at sign-in.
- The server's address is spelled one way (`kimai::server_key`), so the same
  server typed with a trailing slash still owns its queue and cache.
- The plugin clears a create id and presence that Kimai's restart copied onto a
  new entry; this was checked on the test server.

Declined: a lost create that another machine moves more than a day before the
retry is posted twice (the lookup searches the day before to the day after, and
issue #69 removes the guess); and presence kept per user id rather than per
server and user id, since one person uses one server.

**A cost of the two-minute rule, accepted.** A stop that finds its entry ended
by another machine ends a run in the same row begun up to two minutes after the
stop, at its start, because the clocks may disagree. It can't tell that from a
quick real restart: the Mac stops offline at 10:00, Peter carries on the same
row on Hostess at 10:01, and when the Mac syncs, the new run ends where it
began. Issue #69 removes the guess.

**What else changed.** `Account` replaces Harvest's user and company in the
state the apps draw: the user's name and id, the server, the time zone, the
first weekday and the weekly hours. Kimai has no account-wide format for
durations, so both apps show hours and minutes. The saved snapshot and queue
are `kimai-cache.json` and `kimai-queue.json`; the Keychain item is
`kimai-credentials`; the GNOME keyring item carries the attribute
`service=kimai`. The Harvest era's files and logins are left where they are,
unread, for phase 6 to drain and delete. The apps' sign-in asks for a server
and a token; the rest of their wording still says Harvest, for phase 5.

### Phase 5: the apps, docs and a release (Mac, then Hostess)

Sign-in already asks for the server address and token (phase 4). Remove
"Harvest" from what the apps say. Show a row whose runs overlap
(`TrackedEntry.overlaps`) and one whose run went past midnight
(`ran_over_a_day`), and let the user fix it, by shortening or deleting a run,
from the day view: every hazard this plan accepts until issue #69 rests on Peter
seeing the overlap. The core computes both flags now; neither app shows them yet. Rewrite the README's
"Connecting to Harvest" section and the parts of "How it works" that explain
Harvest's behaviour. Update `CLAUDE.md`. Release 0.3.0 with the Mac zip and the
`.deb`.

### Phase 6: switch over (Hostess and the Mac)

Stop tracking in Harvest. Let both machines drain their queues to Harvest and
check that nothing is waiting. Run the phase 0 script again, then the import,
which brings Kimai up to date with every change in Harvest since the first run.
Compare the totals again. December's invoices come from Harvest, so only now
is Harvest's last invoice number known: set Kimai's numbering to continue after
it (21 was the last on 2026-12-14).
Install the new release on both machines and sign in to Kimai. Delete the trial
containers if they are still there.

## Open questions

- **Settled: December's invoices come from Harvest** (Peter, 2026-12-14). They
  stay with the rest of the archive, and the final import then marks that time
  as invoiced in Kimai.

- **History.** This plan imports all of it, which also keeps "which time has
  been invoiced" true for old work. Peter hasn't confirmed that he wants it, or
  whether a cutover date would be enough.
- **Tax and currency on invoices.** None of the 19 Harvest invoices has a tax
  line, and all are in USD. Peter hasn't said whether that will change. Both are
  settings on Kimai's invoice template and customers, so they would change
  phase 1, not the port.
