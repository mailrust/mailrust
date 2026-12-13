# Lists and subscribers

A list is the people who asked to hear from you. Under **Newsletters**, **New list** creates one; its settings hold the mailbox it sends from, the sender name, where replies go, the footer and the subscribers' language.

> **Business.** Newsletters are part of the Business edition. [Try it free for 14 days](/docs/admin/license#try-business) or install a license key.

## Getting subscribers

| Way | How |
|---|---|
| Sign-up form | A page where people subscribe themselves. Link to it, or embed the unstyled form on your site: it picks up the site's styles and has a hidden trap for bots |
| Add subscribers | Paste addresses, one per line with an optional name, or a table with a header row such as `email;name;city;tags`. Give tags to everyone added, and choose whether the welcome series starts for them |
| Your site | Through the [API](/docs/api/subscribers) |

## Moving from another service

Export the contacts from the old service and paste or upload the file as it is into **Add subscribers**. Commas, semicolons and tabs all work, and the columns are found by their names: `Email Address`, `EMAIL`, `FNAME`, `First Name`, `LASTNAME` and the like. Other columns become custom fields; the old service's own bookkeeping (ratings, opt-in times, coordinates) is left out.

People who left the old service are not added. They go to the stop list, so nothing is ever sent to them after the move, and the result names how many there were:

| Service | What says a person left |
|---|---|
| Mailchimp | The unsubscribed and cleaned exports (`UNSUB_TIME`, `CLEAN_TIME`). Upload the subscribed file and these two |
| Brevo | Blocklisted or unsubscribed in the contact's subscription columns |
| Kit, MailerLite, listmonk, Sendy and others | A status column saying unsubscribed, bounced, complained, cleaned or inactive |

A column called like a status but holding something else, such as `State: Texas`, stays a field.

## Confirmation

With **Form sign-ups must confirm via a link in an email** on, a person who signs up gets an email with **Confirm subscription** and joins only after pressing it. Nobody can sign someone else up: without the click that person gets nothing. **Resend confirmation** sends it again.

## Subscribers

Each subscriber has a state (**pending**, **subscribed**, **unsubscribed**, **bounced**, **complaint**), tags, custom fields used in emails, where they came from, and when they last read. **Unsubscribe** removes a person; only they can subscribe again.

**Download subscribers as a table** exports the list.

## Leaving

Every email carries an unsubscribe link, and mail programs show their own unsubscribe button. A person who unsubscribes is never written to again from that list; addresses that bounce or complain are stopped by themselves.

## The footer

**Email footer** says who is writing and why the person gets the email. Bulk-mail laws ask for a postal address. The unsubscribe line is added under it automatically.
