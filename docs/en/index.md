# Introduction

mailrust is a mail client you run on your own server: a fast inbox for every mailbox you have, with newsletters, follow-up sequences for your leads and customers, deliverability tools and a way for AI agents to work with your mail.

It is not a mail server. mailrust connects to the mailboxes you already have, over IMAP and SMTP, and to Gmail and Microsoft 365 with OAuth. Your mail stays where it is; mailrust keeps an index, your contacts and its settings in one file next to the program.

## What is inside

| Area | What it does |
|---|---|
| Mail | Split inbox, threads, search with operators, snooze, undo send, follow-up reminders, shared mailboxes with assignments |
| Sequences | Follow-ups for website leads and customers that stop on reply, A/B variants, domain warm-up, a pipeline from the first reply to the deal |
| Newsletters | Lists with double opt-in, an issue builder, drip series, opens and clicks, bounces and complaints |
| Deliverability | SPF, DKIM and DMARC checks, blocklists, DMARC reports, inbox placement tests, your own link domain |
| AI agents | An MCP server: Claude, ChatGPT, Cursor or your own agent work with your mail, within the rights you give |
| Administration | People and roles, mailbox access, an audit log, retention rules, single sign-on |

## How it runs

mailrust is one static program for Linux. The installer puts it on a server with systemd, and it either sits behind your web server or serves HTTPS on its own with a Let's Encrypt certificate. Updates are signed, and a failed update rolls back by itself.

## Where to start

| You want to | Read |
|---|---|
| Put mailrust on a server | [Install](/docs/getting-started/install), then [First run](/docs/getting-started/first-run) and [Connect a mailbox](/docs/getting-started/mailboxes) |
| Work with your mail | [Inbox](/docs/mail/inbox), [Writing](/docs/mail/writing), [Search](/docs/mail/search) |
| Follow up with leads and customers | [Campaigns](/docs/outreach/campaigns) and [Sending safely](/docs/outreach/sending) |
| Run a newsletter | [Lists and subscribers](/docs/newsletters/lists) and [Issues](/docs/newsletters/issues) |
| Let Claude or ChatGPT work with your mail | [AI agents](/docs/agents/overview) |
| Run the installation | [Admin console](/docs/admin/console) and [Running mailrust](/docs/running/configuration) |
| Connect your site or CRM | [API](/docs/api/overview) and [Webhooks](/docs/api/webhooks) |

See [what's new](/docs/changelog) in the latest release.
