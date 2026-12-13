<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/banner-dark.webp">
  <img alt="mailrust: team email, newsletters and AI agents on your own server" src=".github/assets/banner-light.webp">
</picture>

<p align="center">
  <a href="https://github.com/mailrust/mailrust/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/mailrust/mailrust?style=flat-square&color=d2ee45&labelColor=111113"></a>
  <a href="LICENSE"><img alt="License: AGPL-3.0" src="https://img.shields.io/badge/license-AGPL--3.0-111113?style=flat-square"></a>
  <img alt="Written in Rust" src="https://img.shields.io/badge/rust-1.97%2B-111113?style=flat-square">
  <a href="https://demo.mailrust.com"><img alt="Live demo" src="https://img.shields.io/badge/live-demo-d2ee45?style=flat-square&labelColor=111113"></a>
</p>

<p align="center">
  <a href="https://mailrust.com">Website</a> ·
  <a href="https://demo.mailrust.com">Live demo</a> ·
  <a href="https://mailrust.com/docs">Documentation</a> ·
  <a href="https://mailrust.com/pricing">Pricing</a> ·
  <a href="https://mailrust.com/changelog">What's new</a>
</p>

**mailrust is a self-hosted email client for teams.** It gives you a fast inbox for every mailbox you already have (Gmail, Microsoft 365 or any IMAP server), with newsletters, follow-up sequences for your leads and customers and deliverability tools built in. It is one Rust binary with an SQLite database on your server. Claude, ChatGPT and Cursor connect over MCP, with the rights you give them.

- **One program, one folder of data.** No Postgres, Redis or queue to run. Install in a minute, update with one command, and a failed update rolls back by itself.
- **Your mail stays where it is.** mailrust is not a mail server: it connects to your mailboxes and keeps its index on your server.
- **Built for teams.** Shared mailboxes with assignments and private notes, so two people never answer the same email.
- **AI agents on a leash.** Agents read, search and draft within the rights you give, per area and per mailbox, and every email they write waits for your approval.

## Install

On a Linux server (x86_64 or ARM) with systemd:

```sh
curl -fsSL https://mailrust.com/install.sh | sh
```

It installs one file, starts the service and prints a link to finish setup in the browser. With nothing else on ports 80 and 443, mailrust serves HTTPS by itself:

```sh
curl -fsSL https://mailrust.com/install.sh | sh -s -- --domain mail.example.com --email you@example.com
```

With Docker:

```sh
curl -fsSL https://mailrust.com/docker/compose.yaml -o compose.yaml
docker compose up -d
```

Updates, backups, proxies and settings: [Running mailrust](https://mailrust.com/docs/running/docker).

## A tour

### One inbox for every mailbox

Split inbox, threads, search with operators, snooze, undo send and follow-up reminders, across all your mailboxes at once. Keyboard first: <kbd>/</kbd> searches, <kbd>J</kbd> <kbd>K</kbd> move, <kbd>E</kbd> archives.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/today-dark.webp">
  <img alt="The Today screen: what waits for your reply, meetings, the week's mail and tasks" src=".github/assets/today-light.webp">
</picture>

**Today** answers "what should I do" instead of "what came in": emails waiting for your reply, people who have not answered you, meetings and tasks.

### AI agents over MCP

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/agents-dark.webp">
  <img alt="An email written by an AI agent waiting for approval" src=".github/assets/agents-light.webp">
</picture>

mailrust is an MCP server with 29 tools across mail, newsletters, sequences, contacts, calendar and tasks. Claude and ChatGPT sign in with OAuth; Cursor and your own agents use a key. Rights are set per area and per mailbox, and nothing leaves until you press **Send**.

### Newsletters to your own subscribers

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/issue-dark.webp">
  <img alt="The email builder with blocks on the left and the subscriber's view on the right" src=".github/assets/issue-light.webp">
</picture>

Lists with double opt-in and one-click unsubscribe, a block builder with ready layouts, drip series, opens, clicks, bounces and complaints. Moving from Mailchimp, Brevo, Kit, MailerLite, listmonk or Sendy: their exports import as they are.

### Numbers without a separate tool

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/stats-dark.webp">
  <img alt="Analytics: received, written, reply time and mail flow" src=".github/assets/stats-light.webp">
</picture>

Replies, reply time and mail flow per mailbox and per person, newsletter and sequence results, and domain records and blocklists checked every day.

## Free and Business

| | **Mail** · free, AGPL-3.0 | **Business** · license key |
|---|:---:|:---:|
| Mailboxes | any number | priced per mailbox |
| Inbox, search, threads, snooze, undo send | ✓ | ✓ |
| Shared mailboxes, assignments, notes | ✓ | ✓ |
| Calendar, contacts, tasks | ✓ | ✓ |
| AI assistant with your own key | ✓ | ✓ |
| Passkeys, two-factor sign-in, PGP | ✓ | ✓ |
| Newsletters and drip series | | ✓ |
| Follow-up sequences, pipeline, A/B variants | | ✓ |
| Deliverability: records, blocklists, DMARC reports, inbox tests | | ✓ |
| AI agents over MCP | | ✓ |
| Single sign-on and audit log | | ✓ |

Every installation can try Business for 14 days: the key comes by email. When a license ends, mail keeps working. Prices: [mailrust.com/pricing](https://mailrust.com/pricing).

## FAQ

**Is mailrust a mail server?**
No. It connects to the mailboxes you already have over IMAP and SMTP, and to Gmail and Microsoft 365 with OAuth. Keep your mail host; mailrust is the app your team works in.

**Where is my data?**
In one folder on your server: an SQLite database, mail bodies and a master key. Mailbox passwords and keys are encrypted with that key. Your mail never goes to mailrust.com. The program talks to mailrust.com only to check for a new release once a day (you can turn it off) and, for Business, to ask for a trial key or a renewed license.

**What does it need to run?**
A Linux server with systemd, x86_64 or ARM, or Docker. One static binary, no other services.

**How do updates work?**
`sudo mailrust update` downloads a signed release, checks it, keeps the previous version and rolls back by itself if the new one does not start. The database is copied before every schema change. Administrators see new releases with what changed in the admin console.

**What does it replace?**
For the team inbox: Front, Help Scout or a shared Gmail. For newsletters: Mailchimp, listmonk or Sendy. mailrust does both on your own server, in one program.

## Licensing

Copyright (C) 2026 Denis Kataev. mailrust is open core:

- The mail client is licensed under the [GNU AGPL v3](LICENSE).
- The files that carry `SPDX-License-Identifier: LicenseRef-mailrust-EE` form mailrust Business and are licensed under the [mailrust Enterprise Edition License](LICENSE-EE). Using them in production needs a license key from [mailrust.com](https://mailrust.com/pricing).

Third-party code keeps its own license: the Rust crates listed in `Cargo.lock` under theirs, and the Geist fonts in `static/fonts` under the [SIL Open Font License](static/fonts/OFL.txt).

Hosting providers who want to offer mailrust to their customers, and companies that need a commercial license for the AGPL parts: support@mailrust.com.

## Building from source

You need Rust 1.97 or newer (edition 2024).

```sh
cargo build --release
cargo test
```

The binary is `target/release/mailrust`. It reads its settings from the environment; see [Configuration](https://mailrust.com/docs/running/configuration).

## Bugs and ideas

mailrust is open source, not open contribution: the code is open to read, run, change and fork, and all of it is written by the mailrust team. Bug reports and ideas are welcome as [issues](https://github.com/mailrust/mailrust/issues/new/choose); pull requests are closed without review. See [CONTRIBUTING.md](CONTRIBUTING.md).

## Security

Please do not open public issues for security problems. See [SECURITY.md](SECURITY.md).
