# What's new

Every release, newest first. Update with `sudo mailrust update`, or run the installer again.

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
