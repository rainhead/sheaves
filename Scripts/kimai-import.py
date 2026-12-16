#!/usr/bin/env python3
"""Bring Sheaves' Kimai server up to date with an archive of Harvest.

Reads an archive made by Scripts/harvest-archive.py, never Harvest itself, so a
run doesn't depend on the Harvest account. Each run makes Kimai match the
archive: it creates what is missing, updates what changed in Harvest (including
time invoiced since), and deletes timesheets whose Harvest entry was deleted.
Timesheets made in Kimai itself are left alone. Then it compares Kimai's totals
with the archive's. See docs/kimai-port.md, phase 2.

Harvest clients become Kimai customers, projects become projects, and tasks become
global activities; each keeps its Harvest id in Kimai's `number` field. Each time
entry becomes one timesheet, tagged "harvest" and matched by the `harvest_id`
custom field that Sheaves' Kimai plugin registers. Harvest kept only hours, so a day's entries are laid end to end from 09:00 in the
order they were made. Archived clients, projects and tasks are hidden in Kimai, so
each run shows them while it writes and hides them again when it is done.

Calls Kimai as the admin, with the token in ~/.config/kimai/curlrc, which it never
prints.

It stops before writing anything when the archive looks incomplete, when it would
delete more than a few timesheets, or once Kimai has issued an invoice: after the
switch, Kimai holds the truth. It never marks time invoiced in Kimai as uninvoiced.

Usage: Scripts/kimai-import.py [--dry-run] [--user peter] <archive folder>
"""

import argparse
import datetime as dt
import glob
import json
import re
import sys
import urllib.error
import urllib.request
from collections import defaultdict
from pathlib import Path

KIMAI = "http://127.0.0.1:8010/api"
CURLRC = Path.home() / ".config/kimai/curlrc"
HARVEST_ID = "harvest_id"
# Every imported timesheet carries this tag from the moment it is made, so one
# left without its harvest_id by an interrupted run can be told from time tracked
# in Kimai.
IMPORT_TAG = "harvest"
DAY_STARTS = dt.time(9, 0)
CUSTOMER_DEFAULTS = {"country": "US", "timezone": "America/Los_Angeles"}


def read_token():
    for line in CURLRC.read_text().splitlines():
        found = re.match(r'\s*header\s*=\s*"Authorization: Bearer ([^"]+)"', line)
        if found:
            return found.group(1)
    sys.exit(f"No bearer token in {CURLRC}")


class Kimai:
    def __init__(self, token, dry_run):
        self._headers = {
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
            "Accept": "application/json",
            # Kimai checks the host name; it is served on localhost.
            "Host": "localhost",
        }
        self.dry_run = dry_run
        self.writes = defaultdict(int)

    def call(self, method, path, body=None):
        if method != "GET":
            self.writes[f"{method} {re.sub(r'/[0-9]+', '/{id}', path)}"] += 1
            if self.dry_run:
                return {"id": None}
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(KIMAI + path, data=data, method=method, headers=self._headers)
        try:
            with urllib.request.urlopen(request, timeout=60) as response:
                text = response.read()
        except urllib.error.HTTPError as error:
            raise RuntimeError(f"{method} {path} failed with {error.code}: {error.read()[:600]!r}") from None
        return json.loads(text) if text else None

    def all_pages(self, path):
        records, page = [], 1
        while True:
            separator = "&" if "?" in path else "?"
            try:
                batch = self.call("GET", f"{path}{separator}size=500&page={page}")
            except RuntimeError as error:
                if " 404:" in str(error):
                    return records
                raise
            records.extend(batch)
            if len(batch) < 500:
                return records
            page += 1


def archived(archive, endpoint, key):
    records = []
    for page in sorted(glob.glob(str(archive / endpoint / "page-*.json"))):
        records.extend(json.loads(Path(page).read_text())[key])
    return records


def ident(value):
    """Kimai returns a related record as its id, or as the record when asked for in full."""
    return value["id"] if isinstance(value, dict) else value


def wall_time(text):
    """Kimai's '2026-01-05T09:00:00-0800' as the wall-clock time it names."""
    return text[:19] if text else None


def patch_differences(current, wanted):
    return {key: value for key, value in wanted.items() if current.get(key) != value}


def ensure_tag(kimai):
    """Kimai's API attaches only tags that exist; it won't make one. The tag is
    hidden, so Kimai never offers it for time tracked there, and hidden tags are
    left out of Kimai's lists, so it is made unless Kimai says it exists."""
    if kimai.dry_run:
        return
    try:
        kimai.call("POST", "/tags", {"name": IMPORT_TAG, "visible": False})
    except RuntimeError as error:
        if "already used" not in str(error):
            raise
        kimai.writes["POST /tags"] -= 1
        if not kimai.writes["POST /tags"]:
            del kimai.writes["POST /tags"]


def find(existing, harvest_id, name_key, claimed):
    """The Kimai record for a Harvest one: by the Harvest id kept in its number,
    or else by name, for a record made before numbers were kept. The name is
    tried only on a record with no Harvest id yet and not already paired in this
    run, so two Harvest records with one name can't share a Kimai record.
    `claimed` collects the ids of the records paired so far."""
    found = next((record for record in existing if record.get("number") == str(harvest_id)), None)
    if found is None:
        found = next((record for record in existing
                      if not record.get("number") and record["id"] not in claimed and name_key(record)),
                     None)
    if found is not None:
        claimed.add(found["id"])
    return found


def sync_activities(kimai, tasks, to_hide):
    existing = kimai.call("GET", "/activities?globals=1&visible=3")
    ids = {}
    claimed = set()
    for task in tasks:
        wanted = {"name": task["name"], "number": str(task["id"]), "visible": True,
                  "billable": task["billable_by_default"]}
        found = find(existing, task["id"], lambda a: a["name"] == task["name"], claimed)
        if found is None:
            ids[task["id"]] = kimai.call("POST", "/activities", wanted)["id"]
        else:
            changes = patch_differences(found, wanted)
            if changes:
                kimai.call("PATCH", f"/activities/{found['id']}", changes)
            ids[task["id"]] = found["id"]
        if not task["is_active"]:
            to_hide.append(f"/activities/{ids[task['id']]}")
    return ids


def sync_customers(kimai, clients, to_hide):
    existing = kimai.call("GET", "/customers?visible=3")
    ids = {}
    claimed = set()
    for client in clients:
        wanted = {"name": client["name"], "number": str(client["id"]), "visible": True,
                  "currency": client["currency"]}
        found = find(existing, client["id"], lambda c: c["name"] == client["name"], claimed)
        if found is None:
            # Harvest keeps an address as one text; Kimai's API wants it in lines.
            # Peter's clients have none, so it isn't copied.
            body = {"billable": True, **CUSTOMER_DEFAULTS, **wanted}
            ids[client["id"]] = kimai.call("POST", "/customers", body)["id"]
        else:
            changes = patch_differences(found, wanted)
            if changes:
                kimai.call("PATCH", f"/customers/{found['id']}", changes)
            ids[client["id"]] = found["id"]
        if not client["is_active"]:
            to_hide.append(f"/customers/{ids[client['id']]}")
    return ids


def project_budget(project):
    """Harvest's budget as Kimai's budget fields. Fails on a kind Kimai can't hold."""
    kind, amount = project["budget_by"], project["budget"] or 0
    if kind in ("none", None) or not amount:
        budget, time_budget = 0.0, 0
    elif kind == "project_cost":
        budget, time_budget = float(amount), 0
    elif kind == "project":
        budget, time_budget = 0.0, round(amount * 3600)
    else:
        sys.exit(f"Project {project['name']}: Harvest budget by {kind!r} has no Kimai equivalent")
    monthly = project.get("budget_is_monthly") and (budget or time_budget)
    # None means a budget for the project's lifetime; leaving it out would keep
    # a monthly budget that Harvest no longer has.
    return {"budget": budget, "timeBudget": time_budget, "budgetType": "month" if monthly else None}


def as_form(project_fields):
    """A project's fields as Kimai's form takes them. It reports `timeBudget` in
    seconds but reads a plain number sent to it as hours, so seconds go as a
    duration in hours, minutes and seconds."""
    fields = dict(project_fields)
    if "timeBudget" in fields:
        seconds = int(fields["timeBudget"])
        fields["timeBudget"] = f"{seconds // 3600}:{seconds % 3600 // 60:02d}:{seconds % 60:02d}"
    return fields


def sync_projects(kimai, projects, customer_ids, to_hide):
    existing = kimai.call("GET", "/projects?visible=3")
    ids = {}
    claimed = set()
    for project in projects:
        if project["bill_by"] not in ("Project", "none"):
            sys.exit(f"Project {project['name']} bills by {project['bill_by']}; only one rate per project is handled")
        customer = customer_ids[project["client"]["id"]]
        wanted = {"name": project["name"], "number": str(project["id"]), "visible": True,
                  "billable": project["is_billable"], "globalActivities": True, **project_budget(project)}
        found = find(existing, project["id"],
                     lambda p: ident(p["customer"]) == customer and p["name"] == project["name"], claimed)
        if found is None:
            project_id = kimai.call("POST", "/projects", as_form({"customer": customer, **wanted}))["id"]
        else:
            project_id = found["id"]
            current = kimai.call("GET", f"/projects/{project_id}")
            changes = patch_differences(current, wanted)
            if changes:
                kimai.call("PATCH", f"/projects/{project_id}", as_form(changes))
        ids[project["id"]] = project_id
        if not project["is_active"]:
            to_hide.append(f"/projects/{project_id}")
        sync_project_rate(kimai, project_id, project["hourly_rate"])
    return ids


def sync_project_rate(kimai, project_id, rate):
    current = [] if project_id is None else kimai.call("GET", f"/projects/{project_id}/rates")
    for_everyone = [r for r in current if r.get("user") is None]
    if rate is None:
        return
    if len(for_everyone) == 1 and for_everyone[0]["rate"] == rate:
        return
    for old in for_everyone:
        kimai.call("DELETE", f"/projects/{project_id}/rates/{old['id']}")
    kimai.call("POST", f"/projects/{project_id or 0}/rates", {"rate": rate})


def laid_out(entries):
    """Each entry's begin and end, laid end to end from 09:00 on its day."""
    by_day = defaultdict(list)
    for entry in entries:
        by_day[entry["spent_date"]].append(entry)
    times = {}
    for day, day_entries in by_day.items():
        date = dt.date.fromisoformat(day)
        cursor = dt.datetime.combine(date, DAY_STARTS)
        for entry in sorted(day_entries, key=lambda e: (e["created_at"], e["id"])):
            # Kimai takes an entry's day from its start. A day holding more than
            # fifteen hours would push a start past midnight, so start from the
            # day's beginning again: overlapping entries are allowed.
            if cursor.date() != date:
                cursor = dt.datetime.combine(date, dt.time(0, 0))
            end = cursor + dt.timedelta(seconds=round(entry["hours"] * 3600))
            times[entry["id"]] = (cursor.isoformat(), end.isoformat())
            cursor = end
    return times


def harvest_id_of(timesheet):
    for meta in timesheet.get("metaFields") or []:
        if meta["name"] == HARVEST_ID and meta.get("value"):
            return int(meta["value"])
    return None


def sync_timesheets(kimai, entries, user_id, project_ids, task_ids, max_deletions):
    existing = kimai.all_pages(f"/timesheets?user={user_id}&full=true")
    by_harvest_id, unclaimed = {}, []
    for timesheet in existing:
        harvest_id = harvest_id_of(timesheet)
        if harvest_id is None:
            unclaimed.append(timesheet)
        else:
            by_harvest_id[harvest_id] = timesheet
    archived_ids = {entry["id"] for entry in entries}
    # Decided before anything is written: an archive missing entries must not
    # delete their timesheets.
    to_delete = [t for harvest_id, t in by_harvest_id.items() if harvest_id not in archived_ids]
    if len(to_delete) > max_deletions:
        sys.exit(f"{len(to_delete)} imported timesheets are no longer in the archive. If Harvest "
                 f"really lost them, run again with --max-deletions {len(to_delete)}.")
    times = laid_out(entries)
    kept_invoiced = []
    for entry in entries:
        begin, end = times[entry["id"]]
        wanted = {
            "project": project_ids[entry["project"]["id"]],
            "activity": task_ids[entry["task"]["id"]],
            "begin": begin,
            "end": end,
            "description": entry["notes"] or None,
            "billable": entry["billable"],
            "exported": entry["is_billed"],
        }
        if entry["billable_rate"] is not None:
            wanted["hourlyRate"] = float(entry["billable_rate"])
        found = by_harvest_id.get(entry["id"])
        if found is None:
            found = adopt(unclaimed, wanted)
            if found is not None:
                kimai.call("PATCH", f"/timesheets/{found['id']}/meta", {"name": HARVEST_ID, "value": str(entry["id"])})
        if found is None:
            created = kimai.call("POST", "/timesheets", {"user": user_id, "tags": IMPORT_TAG, **wanted})
            if created["id"] is not None:
                kimai.call("PATCH", f"/timesheets/{created['id']}/meta", {"name": HARVEST_ID, "value": str(entry["id"])})
            continue
        current = {
            "project": ident(found["project"]),
            "activity": ident(found["activity"]),
            "begin": wall_time(found["begin"]),
            "end": wall_time(found["end"]),
            "description": found.get("description") or None,
            "billable": found["billable"],
            "exported": found["exported"],
        }
        # Kimai's list of timesheets leaves out the hourly rate, so compare the
        # amount it gives instead: a different rate gives a different amount.
        # The amount only shows the rate is right while the duration is unchanged,
        # so a new duration always sends the rate too.
        same_times = (current["begin"], current["end"]) == (wanted["begin"], wanted["end"])
        if "hourlyRate" in wanted and same_times:
            hours = round(entry["hours"] * 3600) / 3600
            if abs(found.get("rate", 0) - hours * wanted["hourlyRate"]) < 0.005:
                current["hourlyRate"] = wanted["hourlyRate"]
        changes = patch_differences(current, wanted)
        # Time invoiced in Kimai stays invoiced, whatever Harvest says, so that
        # an import never offers billed time to be billed again.
        if changes.get("exported") is False:
            del changes["exported"]
            kept_invoiced.append(entry["id"])
        tags = found.get("tags") or []
        if IMPORT_TAG not in tags:
            changes["tags"] = ",".join([*tags, IMPORT_TAG])
        if changes:
            kimai.call("PATCH", f"/timesheets/{found['id']}", changes)
    for timesheet in to_delete:
        kimai.call("DELETE", f"/timesheets/{timesheet['id']}")
    for harvest_id in kept_invoiced:
        print(f"  Harvest entry {harvest_id} isn't invoiced in Harvest but is in Kimai; left invoiced")


def adopt(unclaimed, wanted):
    """A timesheet this script created but didn't get to label, if a run was cut short.
    Only one carrying the import's tag qualifies, so time tracked in Kimai is never
    taken for it."""
    for timesheet in unclaimed:
        if (IMPORT_TAG in (timesheet.get("tags") or [])
                and wall_time(timesheet["begin"]) == wanted["begin"] and wall_time(timesheet["end"]) == wanted["end"]
                and ident(timesheet["project"]) == wanted["project"]
                and ident(timesheet["activity"]) == wanted["activity"]
                and (timesheet.get("description") or None) == wanted["description"]):
            unclaimed.remove(timesheet)
            return timesheet
    return None


def kimai_totals(kimai, user_id):
    """The same figures as the archive's totals.json, counted from Kimai's imported
    timesheets. Time tracked in Kimai itself isn't in the archive, so it is left out."""
    customers = {c["id"]: c["name"] for c in kimai.call("GET", "/customers?visible=3")}
    project_customer = {p["id"]: ident(p["customer"]) for p in kimai.call("GET", "/projects?visible=3")}
    by_month = defaultdict(lambda: {"hours": 0.0, "billable_hours": 0.0, "amount": 0.0})
    uninvoiced = defaultdict(lambda: {"hours": 0.0, "amount": 0.0})
    timesheets = [t for t in kimai.all_pages(f"/timesheets?user={user_id}&full=true")
                  if harvest_id_of(t) is not None]
    for timesheet in timesheets:
        client = customers[project_customer[ident(timesheet["project"])]]
        row = by_month[f"{client}\t{wall_time(timesheet['begin'])[:7]}"]
        hours = timesheet["duration"] / 3600
        row["hours"] += hours
        if timesheet["billable"]:
            row["billable_hours"] += hours
            row["amount"] += timesheet["rate"]
            if not timesheet["exported"]:
                uninvoiced[client]["hours"] += hours
                uninvoiced[client]["amount"] += timesheet["rate"]
    rounded = lambda d: {k: round(v, 4) for k, v in d.items()}  # noqa: E731
    return {
        "entries": len(timesheets),
        "by_client_and_month": {k: rounded(v) for k, v in sorted(by_month.items())},
        "uninvoiced_by_client": {k: rounded(v) for k, v in sorted(uninvoiced.items())},
    }


def compare(expected, actual):
    """Prints each figure that differs by more than rounding. Returns whether all match."""
    problems = []
    if expected["entries"] != actual["entries"]:
        problems.append(f"entries: archive {expected['entries']}, Kimai {actual['entries']}")
    for section in ("by_client_and_month", "uninvoiced_by_client"):
        for key in sorted(set(expected[section]) | set(actual[section])):
            want, have = expected[section].get(key, {}), actual[section].get(key, {})
            for figure in sorted(set(want) | set(have)):
                if abs(want.get(figure, 0) - have.get(figure, 0)) > 0.005:
                    problems.append(f"{section} {key.replace(chr(9), ' ')} {figure}: "
                                    f"archive {want.get(figure, 0)}, Kimai {have.get(figure, 0)}")
    for problem in problems:
        print("  differs:", problem)
    return not problems


def check_archive(archive, entries, expected):
    """Stops on an archive that is missing anything, or holds fewer entries than
    Harvest said it had. Runs before anything is written to Kimai."""
    for endpoint in ("clients", "projects", "tasks", "time_entries"):
        if not glob.glob(str(archive / endpoint / "page-*.json")):
            sys.exit(f"{archive} has no {endpoint}; is it an archive made by Scripts/harvest-archive.py?")
    for page in sorted(glob.glob(str(archive / "time_entries" / "page-*.json"))):
        total = json.loads(Path(page).read_text()).get("total_entries")
        if total is not None and total != len(entries):
            sys.exit(f"{page} says Harvest held {total} entries, but the archive has {len(entries)}")
    if len(entries) != expected["entries"]:
        sys.exit(f"totals.json counts {expected['entries']} entries, but the archive has {len(entries)}")
    if not entries:
        sys.exit("The archive has no time entries")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("archive", type=Path)
    parser.add_argument("--user", default="peter", help="the Kimai user the time belongs to")
    parser.add_argument("--dry-run", action="store_true", help="say what would change, and change nothing")
    parser.add_argument("--max-deletions", type=int, default=5, metavar="N",
                        help="stop rather than delete more than N imported timesheets (default 5)")
    parser.add_argument("--after-kimai-invoicing", action="store_true",
                        help="run even though Kimai has issued invoices")
    args = parser.parse_args()

    if not (args.archive / "totals.json").is_file():
        sys.exit(f"{args.archive} has no totals.json; is it a complete archive?")
    expected = json.loads((args.archive / "totals.json").read_text())
    entries = archived(args.archive, "time_entries", "time_entries")
    check_archive(args.archive, entries, expected)
    running = [e["id"] for e in entries if e["is_running"]]
    if running:
        sys.exit(f"Harvest entries {running} were running when archived; stop them and archive again")

    kimai = Kimai(read_token(), args.dry_run)
    users = {u["username"]: u for u in kimai.call("GET", "/users?visible=3")}
    if args.user not in users:
        sys.exit(f"No Kimai user named {args.user}")
    user_id = users[args.user]["id"]
    # Times are sent and read as wall-clock times in the zone of whoever calls,
    # and an entry's day comes from its start in its owner's zone.
    admin_zone = kimai.call("GET", "/users/me")["timezone"]
    if admin_zone != users[args.user]["timezone"]:
        sys.exit(f"The admin's time zone ({admin_zone}) isn't {args.user}'s "
                 f"({users[args.user]['timezone']}); entries would land on the wrong days")
    # After the switch, time is invoiced in Kimai and edited there. An import
    # then would put back Harvest's view of it.
    if kimai.call("GET", "/invoices") and not args.after_kimai_invoicing:
        sys.exit("Kimai has issued invoices, so the switch is over and Kimai holds the truth. "
                 "Pass --after-kimai-invoicing only if you mean to overwrite it from Harvest.")

    # Kimai refuses time for a hidden customer, project or activity, so each is
    # visible while the timesheets are written, and what Harvest had archived is
    # hidden again afterwards, even when writing fails.
    to_hide = []
    try:
        ensure_tag(kimai)
        task_ids = sync_activities(kimai, archived(args.archive, "tasks", "tasks"), to_hide)
        customer_ids = sync_customers(kimai, archived(args.archive, "clients", "clients"), to_hide)
        project_ids = sync_projects(kimai, archived(args.archive, "projects", "projects"), customer_ids, to_hide)
        if args.dry_run and None in [*task_ids.values(), *customer_ids.values(), *project_ids.values()]:
            print("Dry run: Kimai lacks customers, projects or activities, so timesheets weren't compared.")
        else:
            sync_timesheets(kimai, entries, user_id, project_ids, task_ids, args.max_deletions)
    finally:
        not_hidden = []
        for path in to_hide:
            try:
                kimai.call("PATCH", path, {"visible": False})
            except RuntimeError as error:
                not_hidden.append(f"{path}: {error}")
        if not_hidden:
            print("Could not hide again what Harvest had archived:", *not_hidden, sep="\n  ", file=sys.stderr)

    for write, count in sorted(kimai.writes.items()):
        print(f"  {'would ' if args.dry_run else ''}{write}: {count}")
    if not kimai.writes:
        print("  Kimai already matched the archive.")
    if args.dry_run:
        return

    if compare(expected, kimai_totals(kimai, user_id)):
        print("Kimai's totals match the archive's.")
    else:
        sys.exit("Kimai's totals differ from the archive's.")


if __name__ == "__main__":
    main()
