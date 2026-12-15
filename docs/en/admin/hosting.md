# Hosting mode

Hosting mode puts mailrust in front of the mail server you already run, for all your customers at once. A customer signs in with their mailbox address and its password, each customer domain works as a space of its own, and Business is turned on per mailbox, by you or by your billing through the [hosting API](/docs/api/hosting).

It is the same binary as every other installation. Nothing extra to install: you turn the mode on in the admin console.

## Turn it on

Open **Admin**, then **Hosting**:

| Field | What it means |
|---|---|
| Receiving (IMAP) | Server, port and encryption of your IMAP server, for example `mail.example.net`, `993`, TLS |
| Sending (SMTP) | The same for SMTP, for example `mail.example.net`, `465`, TLS |
| Certificate fingerprint | Only for a server with a self-signed certificate: its SHA-256 fingerprint. Empty means the usual check |
| Domains | Whose mailboxes may sign in, separated by commas. Empty means any domain your mail server accepts |
| Business on for new mailboxes | Off by default: a customer gets free mail, and Business is turned on for the mailboxes that bought it |
| Emails a day per mailbox | How many emails a customer mailbox may send in a day, 500 by default. 0 means no limit |

Before turning the mode on, mailrust checks that your IMAP server answers at that address. If it does not, nothing is saved.

## What needs a license

Mail itself is free and never stops: customers signing in with their mailbox, spaces and the whole mail client work without a key, and keep working when a license ends. A Business license adds your brand, the [hosting API](/docs/api/hosting) and Business per mailbox.

The license counts your own staff mailboxes and the customer mailboxes with Business on. Free customer mailboxes are not counted. The bill for a month is its highest day: mailrust writes down the Business count every hour and keeps the peak. Over 1000 mailboxes, write to [support@mailrust.com](mailto:support@mailrust.com) for a price.

## Partner billing

Become a partner on [mailrust.com/hosting](https://mailrust.com/hosting): the checkout takes a card, and the partner key arrives by email at once. Paste it under **Admin → License**. Nothing is charged up front.

Once an hour your installation tells mailrust.com one number: how many mailboxes the license counts. Nothing else leaves your server: no addresses, no mail, no customer names. At the end of each month your card pays for the highest number of that month. Invoices and the card are in the billing portal linked from your account on mailrust.com.

The key renews by itself after each paid month, while the installation keeps reporting. If a payment fails, the card is retried over the following weeks. If the key runs out, your brand, the API and Business stop after 7 days of grace. Customer mail keeps working.

## A server per domain

When some customer domains live on another mail server, add it under **Hosting → Domains on other servers**: the domain, its IMAP and SMTP. Mailboxes of that domain sign in there, and the ones already connected move to it at once. Removing the row moves them back to the main server. Your billing can do the same through the API.

## How a customer signs in

With the mode on, the sign-in page asks for an email address. The address and password go to your IMAP server, and only your server decides:

- the server accepts them: on the first sign-in mailrust creates the person and connects the mailbox, with no second account and no setup;
- the server refuses them: "wrong login or password", the same as for a mistyped password;
- the server does not answer: the customer is told the mail server is not answering, and the attempt does not count toward the lock.

mailrust has no password of its own for these people. When a customer changes the password where they manage their mail, the next sign-in here takes the new one. Your own staff keep signing in with their mailrust logins, and a customer cannot take over a staff login.

### When your server stops taking the password

If the password changed in your panel, or the mailbox was deleted, your server refuses the saved password the next time mailrust syncs. Then mailrust stops trying it, so your fail2ban has nothing to ban. The customer's open sessions close, and Business work of that mailbox pauses. The mailbox does not count toward the license. The next sign-in with the right password brings everything back. Your billing can also send the new password through the API.

### Password guessing and fail2ban

mailrust locks an address and a network address after repeated wrong passwords. Every sign-in also tells your IMAP server who is really at the screen: `ID ("x-originating-ip" "…")`. For Dovecot to use that address, add the mailrust server to `login_trusted_networks`. Then a guesser is logged and banned by their own address. Without it every attempt comes from mailrust, and one guesser could get mailrust banned for all customers. In that case also add the mailrust address to fail2ban's `ignoreip`.

### Resting mailboxes

A customer mailbox nobody has opened for 14 days and without Business is synced every 6 hours instead of waiting for new mail live. It wakes up as soon as the customer signs in. This keeps thousands of forgotten mailboxes from holding connections to your server.

## Spaces

Each customer domain is a space. Inside it people share mailboxes with each other and keep a shared directory of contacts. From one space nothing of another is visible: not its people, not its directory, not its address suggestions. Granting access to a mailbox or sharing a campaign with someone from another space is refused by the server, not only hidden on the screen.

Your staff (people without a domain space) see every customer, as administrators always did.

The **Customers** table under **Hosting** lists each domain with its mailboxes, how many have Business and how many signed in during the last 30 days.

## Business per mailbox

With a license, Business is on for the installation, and in hosting mode it is also turned on per mailbox. A customer without it sees the Business sections with the words "ask your hosting provider to turn it on"; their site keys and AI agents get a refusal that says the same.

Every customer mailbox has a daily email limit, Business or not: one spammer must not get your server blacklisted. Emails over it wait until the next day (UTC) and are not lost. Campaigns and newsletters stop at the limit and go on the next day. Set a different limit for one mailbox through the API.

When Business is turned off for a mailbox, its work stops cleanly: running sequences and newsletters are paused, scheduled newsletters go back to drafts, warm-up stops. Turned on again, everything is where it was left, and the customer resumes it.

## Your brand

Under **Admin → Brand** you set the product name, the accent colour and the logo (PNG, JPEG, WebP or SVG, up to 512 KB). They replace mailrust on every screen, on the sign-in page, in the tab icon and in the installed app. Text on the accent turns dark or light by itself. **Back to mailrust** removes all three.

How the logo shows:

| What you set | What customers see |
|---|---|
| Logo and name | Your logo with the name next to it |
| Logo and **The name is in the logo** | Only your logo, a little larger. The name stays in the tab title and on the phone |
| Name only | The name alone, without the mailrust mark |

The brand shows in hosting mode with an active license. Without either, it stays saved and the screens look like mailrust.

## Your billing

Your billing or control panel talks to mailrust over the [hosting API](/docs/api/hosting): it adds and removes mailboxes, turns Business on and off, suspends a customer and reads what to bill.
