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

### Phase 4: port the core (either machine, several days; Opus)

Replace `client.rs` and `models.rs` with a client for Kimai's API, and rework
the queue, the tracker and the presence board (`peers/board.rs`) as phase 3
decided. Signing in takes a server address and an API token, not an account id
and a token. Locking comes from `exported`. Harvest's and Kimai's ids are both
integers, so the saved snapshot and the queue's record of resolved ids must be
discarded at the switch, not only the changes still waiting. Rebuild the demo
account and the test fixtures from real responses recorded
from a scratch Kimai, not written by hand. Keep the existing tests' intent: they
are the specification of how the tracker behaves.

This phase changes the data model and the sync, so it gets a Fable review of
the code alongside CodeRabbit's.

If time runs short, ship grouping for display, resume and delete first, and let
editing a total change only the latest entry.

### Phase 5: the apps, docs and a release (Mac, then Hostess)

Change sign-in on the Mac and in the GNOME app to ask for the server address
and token. Remove "Harvest" from what the apps say. Rewrite the README's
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
