# What's new

Every release, newest first. Update with `sudo mailrust update`, or run the installer again.

## 1.2.0

December 16, 2026. The interface in ten languages.

### New

- Eight new interface languages: German, Dutch, French, Spanish, Italian, Polish, Brazilian Portuguese and Czech, next to English and Russian. mailrust picks the browser's language; the switch is on the sign-in page and in **Settings**.
- Numbers, dates and counted words follow each language: "1.234,5" in German, "1 234,5" in French, "21 wiadomości" in Polish, "0 message" in French.
- Ready campaign chains and newsletter layouts are written in every language, with a greeting that reads right with a name and without one.
- **Translate** in the editor offers your own language next to English.

### Changed

- The check before a campaign starts catches the places left for your words in every language: "[ergänzen: …]", "[à compléter : …]", "[uzupełnij: …]" and the rest.
- The language list on the sign-in page opens upwards, so all ten languages fit on the screen.
- A card title on a narrow screen keeps room for its words: the buttons beside it move under it instead of squeezing it.

## 1.1.0

December 15, 2026. Hosting mode: one mailrust for all the mailboxes of a hosting provider.

### New

- Hosting mode in **Admin → Hosting**: customers sign in with their mailbox address and its password, checked by your IMAP server. The person and the mailbox are created at the first sign-in; no second account.
- A space per customer domain: its people, shared mailboxes, directory and suggestions stay inside the domain.
- Your brand in **Admin → Brand**: your product name, accent colour and logo on every screen, on the sign-in page and in the emails mailrust writes.
- Business per mailbox: turn it on only for the mailboxes that pay for it. Mail itself works for everyone and never stops when a license ends.
- The hosting API `/api/hosting/v1`: add, suspend and remove mailboxes, domains with a mail server of their own, and usage to bill in one request.
- Protection for your mail server: the visitor's address goes to IMAP, so fail2ban bans the one guessing passwords, not mailrust. A mailbox whose password stopped working is not tried again until someone signs in with the right one.
- A daily sending limit per customer mailbox, 500 by default; campaigns and newsletters wait for the next day.
- Customer mailboxes nobody opened for 14 days and without Business sync every 6 hours instead of holding a connection open.
- Hosting partner licenses are billed each month by the most mailboxes with Business on any day of that month.

### Changed

- Agents and Licenses open without reloading the page.
- A new app icon: the dark mark on lime.

## 1.0.0

The first open source release. The source code is public under AGPL-3.0; Business features are under the Business license.

### New

- Mail is free and open source. Business (outreach, newsletters, deliverability, AI agents, single sign-on, audit) is priced per mailbox, with a 14-day trial sent to your email.
- Sequences start by themselves: when a person subscribes to a list, gets a label or clicks a link in a newsletter.
- Moving from Mailchimp, Brevo, Kit, MailerLite, listmonk, Sendy and others: their exports import as they are, unsubscribed and bounced addresses go to the stop list.
- The email builder: cards, two columns, quotes, social links, drag and drop, ready-made layouts.
- Documentation inside every installation at `/docs`, also as Markdown for AI agents (`/llms.txt`).
- Docker image and a one-file compose setup.
- Releases for ARM servers (aarch64).
- Administrators see a new release in **Admin → Overview** with what changed; after an update everyone sees a short note once.
- Every agent tool parameter has a description.
- Responses are compressed; HTTPS of its own sends HSTS.
- `MAILRUST_SLOW_SQL_MS` logs slow database queries.

### Fixed

- Folders with more than 32,766 emails now sync.
- The mail screen of a mailbox with 200,000 emails opens in 48 ms instead of 707.
- Downloading attachments of an email with a non-English subject no longer fails.
- All log messages are in English.

### Security

- Dependencies updated: 64 known vulnerabilities in third-party libraries closed, including the bundled SQLite.
- Trial keys are limited per address and per hour.

## 0.9.0

October 17, 2026. The first public release.

- Install with one command on any Linux server with systemd, behind your web server or with HTTPS of its own.
- Finish setup in the browser with a one-time link: the first administrator and the installation's address.
- `mailrust update`: signed releases, a checksum, the previous version kept and an automatic rollback.
- A copy of the database is taken before every schema upgrade.
- AI agents over MCP: 29 tools across mail, outreach, newsletters, contacts, calendar, tasks and insights, with rights per area and per mailbox and approval before sending.
- claude.ai and ChatGPT sign in with OAuth 2.1: a consent screen, PKCE, refresh rotation and client metadata documents.
- A new mark: the M-envelope.
