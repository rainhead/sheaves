#!/usr/bin/env python3
"""Copy everything in Peter's Harvest account to raw JSON, before the account ends.

Runs on a GNOME desktop where the Sheaves app is signed in: it reads the account
id and token from the keyring entry the app keeps (see
crates/sheaves-gnome/src/keyring.rs), holds them in memory, and never prints them.

Each page of each endpoint is saved exactly as Harvest returned it, under
<archive>/<endpoint>/page-NNNN.json. Each invoice's PDF is saved too, and
totals.json records what an import into Kimai has to reproduce, and which
invoices bill more or less than their time entries. See docs/kimai-port.md,
phase 0.

Exits with an error, after saving what it could, when anything the import or the
record of billing needs is missing: an endpoint it can't read, an endpoint that
returned fewer records than it said it holds, or an invoice's PDF, messages or
payments. Archive into a new, empty folder each time.

Usage: Scripts/harvest-archive.py <archive folder>
"""

import json
import sys
import time
import urllib.error
import urllib.request
from collections import defaultdict
from pathlib import Path

import gi

gi.require_version("Secret", "1")
from gi.repository import Secret  # noqa: E402

API = "https://api.harvestapp.com/v2/"
USER_AGENT = "Sheaves archive (https://github.com/rainhead/sheaves)"

# Endpoints that return one object.
SINGLE = ["users/me", "company"]
# Endpoints that return pages of records, keyed by the list's name in each page.
PAGED = {
    "clients": "clients",
    "contacts": "contacts",
    "projects": "projects",
    "tasks": "tasks",
    "task_assignments": "task_assignments",
    "user_assignments": "user_assignments",
    "users": "users",
    "roles": "roles",
    "time_entries": "time_entries",
    "invoices": "invoices",
    "invoice_item_categories": "invoice_item_categories",
    "estimates": "estimates",
    "estimate_item_categories": "estimate_item_categories",
    "expenses": "expenses",
    "expense_categories": "expense_categories",
}
# Endpoints the import into Kimai, or the record of what was billed, can't do
# without. The archive fails if any of them can't be read.
REQUIRED = {"clients", "projects", "tasks", "task_assignments", "time_entries", "invoices"}
# Pages of records that belong to each invoice.
PER_INVOICE = {"messages": "invoice_messages", "payments": "invoice_payments"}


def read_login():
    schema = Secret.Schema.new(
        "com.rainhead.Sheaves",
        Secret.SchemaFlags.DONT_MATCH_NAME,
        {"application": Secret.SchemaAttributeType.STRING},
    )
    stored = Secret.password_lookup_sync(
        schema, {"application": "com.rainhead.Sheaves"}, None
    )
    if stored is None:
        sys.exit("No Sheaves login in the keyring. Sign in to Sheaves on this machine first.")
    login = json.loads(stored)
    return login["account_id"], login["token"]


class Harvest:
    def __init__(self, account_id, token):
        self._headers = {
            "Authorization": f"Bearer {token}",
            "Harvest-Account-Id": account_id,
            "User-Agent": USER_AGENT,
            "Accept": "application/json",
        }

    def get(self, url):
        """Returns the response's bytes, or None when the token may not read it."""
        request = urllib.request.Request(url, headers=self._headers)
        for attempt in range(5):
            try:
                with urllib.request.urlopen(request, timeout=60) as response:
                    return response.read()
            except urllib.error.HTTPError as error:
                if error.code in (401, 403, 404):
                    return None
                if error.code == 429 or error.code >= 500:
                    time.sleep(int(error.headers.get("Retry-After", "15")))
                    continue
                raise
        raise RuntimeError(f"{url} kept failing")


def fetch_pdf(url):
    """An invoice's PDF, which is public at its address and needs no token, or
    None and the reason it couldn't be fetched. Retried as `Harvest.get` retries,
    and also after a dropped connection, a failed lookup or a timeout, so one
    invoice can't end the whole archive."""
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    problem = "kept failing"
    for attempt in range(5):
        try:
            with urllib.request.urlopen(request, timeout=60) as response:
                return response.read(), None
        except urllib.error.HTTPError as error:
            if error.code != 429 and error.code < 500:
                return None, f"failed with {error.code}"
            problem = f"kept failing with {error.code}"
            time.sleep(int(error.headers.get("Retry-After", "15")))
        except OSError as error:
            problem = f"could not be fetched: {error}"
            time.sleep(15)
    return None, problem


def save(path, body):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(body)


class Incomplete(Exception):
    """An endpoint returned fewer records than it said it holds."""


def fetch_pages(harvest, folder, url, key):
    """Saves every page, following Harvest's next links. Returns all the records,
    or None when the token may not read the endpoint at all."""
    records = []
    number = 1
    expected = None
    while url:
        body = harvest.get(url)
        if body is None:
            if number > 1:
                raise Incomplete(f"{folder}: page {number} could not be read")
            return None
        save(folder / f"page-{number:04}.json", body)
        page = json.loads(body)
        records.extend(page[key])
        expected = page.get("total_entries", expected)
        url = page.get("links", {}).get("next")
        number += 1
    if expected is not None and len(records) != expected:
        raise Incomplete(f"{folder}: {len(records)} records, but Harvest said {expected}")
    return records


def totals(entries):
    """Hours and amounts per client and month, and the time not yet invoiced."""
    by_month = defaultdict(lambda: {"hours": 0.0, "billable_hours": 0.0, "amount": 0.0})
    uninvoiced = defaultdict(lambda: {"hours": 0.0, "amount": 0.0})
    for entry in entries:
        client = (entry.get("client") or {}).get("name", "(no client)")
        month = entry["spent_date"][:7]
        row = by_month[f"{client}\t{month}"]
        row["hours"] += entry["hours"]
        amount = entry["hours"] * (entry.get("billable_rate") or 0) if entry["billable"] else 0
        if entry["billable"]:
            row["billable_hours"] += entry["hours"]
            row["amount"] += amount
            if not entry["is_billed"]:
                uninvoiced[client]["hours"] += entry["hours"]
                uninvoiced[client]["amount"] += amount
    rounded = lambda d: {k: round(v, 4) for k, v in d.items()}  # noqa: E731
    return {
        "entries": len(entries),
        "by_client_and_month": {
            key: rounded(value) for key, value in sorted(by_month.items())
        },
        "uninvoiced_by_client": {key: rounded(value) for key, value in sorted(uninvoiced.items())},
    }


def subtotal(invoice):
    """An invoice's amount before tax and discount, which is what its lines add
    up to. Harvest's `amount` includes both; a tax or discount it doesn't have
    is null. Billed expenses would count here too, but Peter tracks none."""
    return (invoice["amount"] - (invoice.get("tax_amount") or 0) - (invoice.get("tax2_amount") or 0)
            + (invoice.get("discount_amount") or 0))


def invoices_unlike_their_time(invoices, entries):
    """Invoices whose lines aren't the time entries billed on them, such as one
    with a line typed in by hand. Kimai knows only the entries, so this is what
    it won't show as invoiced."""
    billed = defaultdict(float)
    for entry in entries:
        if entry.get("invoice"):
            billed[entry["invoice"]["id"]] += entry["hours"] * (entry.get("billable_rate") or 0)
    return [
        {"number": invoice["number"], "issued": invoice["issue_date"], "amount": invoice["amount"],
         "time_entries": round(billed[invoice["id"]], 2)}
        for invoice in invoices
        if abs(subtotal(invoice) - billed[invoice["id"]]) > 0.005
    ]


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    archive = Path(sys.argv[1])
    # Pages left from an earlier run would be read as part of this one.
    if archive.exists() and any(archive.iterdir()):
        sys.exit(f"{archive} isn't empty; archive into a new folder")
    archive.mkdir(parents=True, exist_ok=True)
    archive.chmod(0o700)
    harvest = Harvest(*read_login())

    for endpoint in SINGLE:
        body = harvest.get(API + endpoint)
        if body is None:
            sys.exit(f"Harvest refused {endpoint}: is the Sheaves login still valid?")
        save(archive / f"{endpoint.replace('/', '-')}.json", body)

    records = {}
    for endpoint, key in PAGED.items():
        per_page = 2000 if endpoint == "time_entries" else 100
        found = fetch_pages(harvest, archive / endpoint, f"{API}{endpoint}?per_page={per_page}", key)
        if found is None:
            if endpoint in REQUIRED:
                sys.exit(f"Harvest refused {endpoint}, which the archive can't do without")
            print(f"  {endpoint}: not readable with this token, skipped")
            continue
        records[endpoint] = found
        print(f"  {endpoint}: {len(found)}")

    company = json.loads((archive / "company.json").read_bytes())
    failures = []
    pdfs = 0
    for invoice in records["invoices"]:
        folder = archive / "invoices-detail" / str(invoice["id"])
        for endpoint, key in PER_INVOICE.items():
            url = f"{API}invoices/{invoice['id']}/{endpoint}"
            if fetch_pages(harvest, folder / endpoint, url, key) is None:
                failures.append(f"invoice {invoice['number']}: its {endpoint} could not be read")
        body, problem = fetch_pdf(f"{company['base_uri']}/client/invoices/{invoice['client_key']}.pdf")
        if body is None:
            failures.append(f"invoice {invoice['number']}: its PDF {problem}")
            continue
        if not body.startswith(b"%PDF"):
            failures.append(f"invoice {invoice['number']}: its PDF address returned something else")
            continue
        save(archive / "invoice-pdfs" / f"{invoice['number']}.pdf".replace("/", "-"), body)
        pdfs += 1
    print(f"  invoice PDFs: {pdfs} of {len(records['invoices'])}")

    summary = totals(records["time_entries"])
    summary["invoices_unlike_their_time"] = invoices_unlike_their_time(records["invoices"], records["time_entries"])
    (archive / "totals.json").write_text(json.dumps(summary, indent=2) + "\n")
    for invoice in summary["invoices_unlike_their_time"]:
        print(f"  invoice {invoice['number']} is for {invoice['amount']}, "
              f"but its time entries come to {invoice['time_entries']}")
    print(f"Saved to {archive}; totals in totals.json")
    if failures:
        print("Incomplete:", *failures, sep="\n  ")
        sys.exit(1)


if __name__ == "__main__":
    try:
        main()
    except Incomplete as error:
        sys.exit(f"Incomplete: {error}")
