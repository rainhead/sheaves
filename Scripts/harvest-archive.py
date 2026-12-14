#!/usr/bin/env python3
"""Copy everything in Peter's Harvest account to raw JSON, before the account ends.

Runs on a GNOME desktop where the Sheaves app is signed in: it reads the account
id and token from the keyring entry the app keeps (see
crates/sheaves-gnome/src/keyring.rs), holds them in memory, and never prints them.

Each page of each endpoint is saved exactly as Harvest returned it, under
<archive>/<endpoint>/page-NNNN.json. Each invoice's PDF is saved too, and
totals.json records what an import into Kimai has to reproduce. See
docs/kimai-port.md, phase 0.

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


def save(path, body):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(body)


def fetch_pages(harvest, folder, url, key):
    """Saves every page, following Harvest's next links. Returns all the records."""
    records = []
    number = 1
    while url:
        body = harvest.get(url)
        if body is None:
            print(f"  {folder.name}: not readable with this token, skipped")
            return None
        save(folder / f"page-{number:04}.json", body)
        page = json.loads(body)
        records.extend(page[key])
        url = page.get("links", {}).get("next")
        number += 1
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


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    archive = Path(sys.argv[1])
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
        if found is not None:
            records[endpoint] = found
            print(f"  {endpoint}: {len(found)}")

    company = json.loads((archive / "company.json").read_bytes())
    pdfs = 0
    for invoice in records.get("invoices", []):
        folder = archive / "invoices-detail" / str(invoice["id"])
        for endpoint, key in PER_INVOICE.items():
            fetch_pages(harvest, folder / endpoint, f"{API}invoices/{invoice['id']}/{endpoint}", key)
        # The client's view of an invoice is public at this address, so it needs no token.
        pdf_url = f"{company['base_uri']}/client/invoices/{invoice['client_key']}.pdf"
        request = urllib.request.Request(pdf_url, headers={"User-Agent": USER_AGENT})
        try:
            with urllib.request.urlopen(request, timeout=60) as response:
                body = response.read()
            if body.startswith(b"%PDF"):
                save(archive / "invoice-pdfs" / f"{invoice['number']}.pdf".replace("/", "-"), body)
                pdfs += 1
        except urllib.error.HTTPError:
            pass
    print(f"  invoice PDFs: {pdfs} of {len(records.get('invoices', []))}")

    summary = totals(records.get("time_entries", []))
    (archive / "totals.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"Saved to {archive}; totals in totals.json")


if __name__ == "__main__":
    main()
