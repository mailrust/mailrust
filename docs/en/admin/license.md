# License and editions

mailrust comes in two editions. **Mail** is free: the whole mail client on any number of mailboxes and people. **Business** adds the tools for sending at scale and for teams, and is turned on by a license key.

## What each edition includes

| | Mail (free) | Business |
|---|---|---|
| Inbox, search, rules, contacts, calendar, tasks | Yes | Yes |
| Gmail and Microsoft 365 sign-in, shared mailboxes | Yes | Yes |
| Writing assistant with your own AI key | Yes | Yes |
| Website API: [send an email](/docs/api/send), [webhooks](/docs/api/webhooks) | Yes | Yes |
| [Sequences](/docs/outreach/campaigns) and their API | | Yes |
| [Newsletters](/docs/newsletters/lists) and their API | | Yes |
| [Deliverability](/docs/deliverability/domains) and warm-up | | Yes |
| [AI agents over MCP](/docs/agents/overview) | | Yes |
| [Single sign-on](/docs/admin/sso) settings and the [audit log](/docs/admin/audit) view | | Yes |

Without Business, these sections say what they do and how to turn them on. Mail is never affected.

## Try Business

Open **Admin**, then **License**, enter your email and choose **Email me a 14-day trial key**. mailrust.com sends a key for 14 days of Business to that address; install it like any other key (below). No card and no account are needed, and one address gets one trial: asking again sends the same key.

A server without internet access can start the trial itself, once:

```bash
sudo -u mailrust mailrust license trial
```

## Install a license key

A key starts with `mrl1.` and arrives by email. Open **Admin**, then **License**, paste the key and choose **Install key**. Line breaks from the email do not matter.

From the server:

```bash
sudo -u mailrust mailrust license set 'mrl1.…'
sudo -u mailrust mailrust license
```

The key is checked on your server against mailrust's signature. The check needs no internet, and a key that was changed in any way does not install.

mailrust talks to mailrust.com in two cases only. When you ask for a trial key, it sends the email you entered. And while a paid key has less than 10 days left, it shows that key to mailrust.com twice a day to fetch the next one of the same subscription, so a renewal installs by itself. Nothing else about your server or your mail leaves it.

## When a license ends

- For **7 days** after the end date Business keeps working, and the License section shows when it turns off. Renew in that week and nothing stops.
- After that, Business turns off. Campaigns, newsletters and warm-up pause where they are and continue once a new key is installed. Your data stays.
- **Mail keeps working** the whole time: reading, writing, search, rules and everything in the free edition.
- People outside keep their rights: unsubscribe links, subscription confirmations and booking pages always work.

## Mailboxes

A license names how many mailboxes it covers; mailboxes that are turned off do not count. If more are connected, Business keeps working: the License section shows a warning, and the difference is counted at renewal.

To pay for more mailboxes, open **Manage subscription** on [your account](https://mailrust.com/account) and change the number. A key for the new number arrives by email at once and runs to the same end date; Polar charges only the difference for the time left.

## Plans and prices

Business is priced per mailbox, from 3 mailboxes: the first 10 at $8 a month, the next 40 at $6, the next 150 at $4, every one after at $3. One more mailbox never lowers the bill. A year costs ten months. Pick the number on [mailrust.com](https://mailrust.com/pricing). For more than 1,000 mailboxes, an invoice or a contract, write to [support@mailrust.com](mailto:support@mailrust.com).
