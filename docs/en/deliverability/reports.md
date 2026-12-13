# Reports and tests

> **Business.** Deliverability and warm-up are part of the Business edition. [Try it free for 14 days](/docs/admin/license#try-business) or install a license key.

## DMARC reports

Mail services send daily reports about mail sent as your domain to the address named in your DMARC record (`rua=mailto:…`). Connect that mailbox to mailrust and the reports are read automatically.

**DMARC reports, 30 days** shows how many emails were sent as the domain, how many passed DMARC, which sources sent them, and what receivers did with the rest: let through, to spam or rejected.

If no reports come, the DMARC record names no address for them.

## Delivery check

**Check delivery from** sends a test email from one of your mailboxes to your other mailboxes, at Gmail, Outlook or anywhere else, and shows where it landed: **inbox**, **spam**, **another folder**, or **never arrived**, with the verdicts of SPF, DKIM and DMARC at the receiver. Connect at least one more mailbox to have somewhere to send to.

The test emails say what they are and can be deleted.

## This week

The page also shows how many campaign and newsletter emails went out this week and how many of them bounced.
