# Sheaves' Kimai server

Sheaves keeps its time in [Kimai](https://www.kimai.org/), run in Docker on Hostess
and reached only over the tailnet, at `https://hostess.tail5d2e45.ts.net:8447`.
[`docs/kimai-port.md`](../../docs/kimai-port.md) explains why, and what each
setting here is for.

## What is where

- **This folder** holds everything that makes the server: the [image](Dockerfile),
  which is Kimai's own with our [plugin](plugins/SheavesBundle) and
  [settings](local.yaml) built in; the [Compose file](compose.yml); and
  [`kimai`](kimai), the script that runs it.
- **`~/kimai`** holds what is particular to this machine: `.env`, with the
  passwords `kimai setup` generated; `data/`, where Kimai keeps the invoices it
  writes and its app secret; and `invoices/` and `export/`, where it keeps
  uploaded templates. The rest of Kimai's `var` folder is replaced on every
  `kimai up`. `~/kimai` belongs to Peter, and Kimai runs as his user so that it
  stays that way.
- **The database** is in the Docker volume `kimai_mysql`. Copying live MySQL files
  gives an inconsistent backup, so the nightly backup takes a dump instead.

## Running it

```sh
deploy/kimai/kimai setup     # once: makes ~/kimai and its .env
deploy/kimai/kimai up        # builds the image and starts Kimai, or restarts it after a change
deploy/kimai/kimai console   # Kimai's bin/console, e.g. `kimai:user:password admin`
deploy/kimai/kimai logs app  # anything else goes to `docker compose`
```

`kimai up` builds from the checkout as it is, so run it from `main`.

The tailnet reaches it through `tailscale serve --bg --https=8447
http://127.0.0.1:8010`, which outlives restarts. Never use `tailscale funnel`.
Both ports are recorded in Hostess's list of ports, `hostess/ports.md` in
`~/dev/workbench`; change it there if they move.

## Users

- **`admin`** manages clients, settings and invoices. Kimai lets only its admin
  roles change time that has been invoiced.
- **`peter`** is the ordinary user that tracks time, and the one Sheaves signs in
  as, so Kimai refuses Sheaves any change to invoiced time.

Both were made with random passwords. Set your own with
`deploy/kimai/kimai console kimai:user:password <user>`, in a terminal of your own.
API tokens are made in each user's profile in the web UI. The setup and the import
use an admin token kept in `~/.config/kimai/curlrc`.

## Settings that must not change

Set in [`local.yaml`](local.yaml). Don't change them under System > Settings or
System > Roles: a value saved there is kept in the database and overrides the
file. Sheaves checks the most important ones when it signs in, and warns.

- **Rounding stays off.** Kimai's default rounds each entry to the minute, which
  adds time every time Sheaves resumes a timer.
- **Overlapping entries stay allowed.** Sheaves sends each machine's runs as
  they happened and marks overlaps for Peter to fix.
- **Entries may end in the future, have no length, and run past a project's
  budget,** and only one timer runs at a time. Otherwise Kimai refuses a stop
  that Sheaves has no way to resend.
- **The ordinary user role can see budgets, what entries earn, and the weekly
  hours.** Sheaves signs in as `peter`, and without these the API quietly leaves
  those fields out.

The [Sheaves plugin](plugins/SheavesBundle) adds custom fields to timesheets:
the presence board, the Harvest id of an imported entry, and the id Sheaves
made for an entry before creating it (from the `X-Sheaves-Create-Id` header).

Invoice numbers continue from Harvest's last one: under System > Settings >
Invoices, the number format is `{c+N}`, where N is Harvest's last invoice number.
That is set at the switch, once December's invoices have gone out from Harvest.

## Backups

`hostess-backup` takes a dump of the database each night, before restic runs,
and backs up `~/kimai`. If the dump fails, or `kimai-db-1` isn't running, the rest
of the backup still runs, but the run fails so that the morning check reports it.
That script lives in `~/dev/workbench` (`hostess/backup/hostess-backup`) and names
the container, so renaming the Compose project or its services means changing it
too. To make a dump yourself, and to check that one restores:

```sh
(umask 077; deploy/kimai/kimai dump > kimai.sql)
deploy/kimai/kimai check-dump kimai.sql   # loads it into a throwaway MySQL and counts rows
```

A dump holds the API tokens in plain text, so keep it private.

## Security fixes

The image installs Debian's security fixes when it is built. To pick up ones
published since, rebuild without Docker's cache and restart:
`kimai build --no-cache`, then `kimai up`. Fixes to Kimai's own PHP libraries
come with Kimai's releases; see below.

## Upgrading

1. Pick a release from [Kimai's releases](https://github.com/kimai/kimai/releases)
   and read its notes for anything about plugins or the API.
2. Change the tag and the digest in the [Dockerfile](Dockerfile) together
   (`docker pull kimai/kimai2:<version>`, then
   `docker image inspect --format '{{index .RepoDigests 0}}' kimai/kimai2:<version>`),
   and the image name in [`compose.yml`](compose.yml). Raise `require` in the plugin's
   [`composer.json`](plugins/SheavesBundle/composer.json) if the release needs it.
3. Make a dump, then `kimai up`. Kimai migrates its database as it starts.
4. Check that the plugin still loads:
   `deploy/kimai/kimai console debug:event-dispatcher 'App\Event\TimesheetMetaDefinitionEvent'`
   lists `MetaFieldSubscriber`.
