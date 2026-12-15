# Hosting API

For hosting providers running mailrust in [hosting mode](/docs/admin/hosting). Your billing or control panel adds mailboxes, turns Business on and off, suspends and removes customers, and reads what to bill.

## Key

Make the key under **Admin → Hosting → Make an API key**. It is shown once: mailrust keeps only its fingerprint. Making a new key stops the old one at once.

Every request carries it:

```
Authorization: Bearer mrh_...
```

Without a key or with a wrong one the answer is `401`. With hosting mode off it is `409` with `hosting_off`. Without a Business license it is `402` with `license`: the API comes with the license, while mail itself works without one.

## Requests

| Method and address | What it does |
|---|---|
| `GET /api/hosting/v1/mailboxes` | All customer mailboxes; `?domain=example.com` for one customer |
| `POST /api/hosting/v1/mailboxes` | Add a mailbox |
| `GET /api/hosting/v1/mailboxes/{email}` | One mailbox |
| `PATCH /api/hosting/v1/mailboxes/{email}` | Business on or off, suspend, new password |
| `DELETE /api/hosting/v1/mailboxes/{email}` | Remove a mailbox from mailrust |
| `GET /api/hosting/v1/domains` | Customers: mailboxes, Business and activity per domain |
| `DELETE /api/hosting/v1/domains/{domain}` | Remove a customer with all its mailboxes |
| `PUT /api/hosting/v1/domains/{domain}/server` | The domain's own mail server |
| `DELETE /api/hosting/v1/domains/{domain}/server` | Back to the main server |
| `GET /api/hosting/v1/usage` | Totals to bill |

## A mailbox

```json
{
  "email": "anna@example.com",
  "domain": "example.com",
  "business": true,
  "active": true,
  "connected": true,
  "refused": false,
  "refused_at": null,
  "send_limit": null,
  "created_at": 1797182686,
  "last_login_at": 1797182690
}
```

`connected` is false while the mailbox waits for its first sign-in. `refused` is true when your mail server stopped taking the saved password (changed in your panel, or the mailbox deleted): mailrust stopped trying it, the customer is signed out, and the mailbox is not billed until the next sign-in with the right password or a `PATCH` with it. `send_limit` is the mailbox's own daily limit; `null` means the one set in the console. Times are Unix seconds.

## Add a mailbox

```bash
curl https://mail.example.net/api/hosting/v1/mailboxes \
  -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"email": "anna@example.com", "business": true}'
```

| Field | What it means |
|---|---|
| `email` | The address. Its domain must be one this installation serves |
| `business` | Optional: Business for this mailbox |
| `password` | Optional: the mailbox password. With it mailrust checks it with your mail server and connects the mailbox right away; without it the mailbox connects at the customer's first sign-in |

The answer is `201` with the mailbox, or `200` if it was already there: repeating the request is safe.

## Change a mailbox

```bash
curl -X PATCH https://mail.example.net/api/hosting/v1/mailboxes/anna@example.com \
  -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"business": false}'
```

| Field | What it does |
|---|---|
| `business` | On or off. Off pauses the mailbox's sequences and newsletters and stops warm-up; on lets the customer resume them |
| `active` | `false` suspends: the customer is signed out at once and cannot sign in. `true` lets them back |
| `password` | The new mailbox password after a change in your panel. mailrust checks it with your mail server first, and a refused mailbox works again |
| `send_limit` | Emails a day for this mailbox. `0` is no limit, `null` goes back to the one set in the console |

Only the fields you send change.

## Remove

`DELETE /mailboxes/{email}` disconnects the mailbox and removes the person with their data in mailrust. Mail on your server is not touched. `DELETE /domains/{domain}` does the same for every mailbox of the customer and answers with the list removed.

## A server per domain

When a customer domain lives on another mail server:

```bash
curl -X PUT https://mail.example.net/api/hosting/v1/domains/example.com/server \
  -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"imap_host": "mx2.example.net", "imap_port": 993, "imap_security": "tls",
       "smtp_host": "mx2.example.net", "smtp_port": 465, "smtp_security": "tls"}'
```

`imap_security` and `smtp_security` are `tls`, `starttls` or `none`; `imap_trust` and `smtp_trust` take a SHA-256 certificate fingerprint for a self-signed certificate. mailrust checks that the IMAP server answers before saving. Mailboxes of the domain that are already connected move at once; `moved` in the answer says how many. `DELETE` on the same address moves them back to the main server. `GET /domains` shows each domain's `server` and the list of `servers`.

## What to bill

```json
{ "ok": true, "at": 1797182686, "domains": 12, "mailboxes": 340, "business": 41, "active_30d": 298,
  "month": "2026-12", "business_month_peak": 44 }
```

Bill Business by `business_month_peak`: the highest count of the month, written down every hour. A mailbox turned on for a day and off again still counts for that month. Free mailboxes are not billed. `GET /domains` gives the numbers per customer.

## Errors

Every error is JSON: `{"ok": false, "error": "code", "message": "words"}`.

| Code | Status | Meaning |
|---|---|---|
| `unauthorized` | 401 | No key or a wrong key |
| `license` | 402 | No Business license on this installation |
| `hosting_off` | 409 | Hosting mode is off |
| `bad_json` | 400 | The body is not the expected JSON |
| `not_admitted` | 422 | The domain is not one this installation serves |
| `password_rejected` | 422 | Your mail server did not accept the password |
| `mail_server` | 502 | Your mail server did not answer; try again |
| `local_login` | 409 | The address is the login of one of your own staff |
| `not_connected` | 409 | A new password for a mailbox that has not signed in yet |
| `not_found` | 404 | No such mailbox in mailrust |
| `bad_limit` | 400 | `send_limit` below zero |
| `bad_server` | 422 | The domain's server lacks a host or has a wrong port or fingerprint |
