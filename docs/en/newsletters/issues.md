# Issues

An issue is one email to the whole list or a part of it.

> **Business.** Newsletters are part of the Business edition. [Try it free for 14 days](/docs/admin/license#try-business) or install a license key.

## Building the email

**New issue** opens the builder. Pick **How the email is built**:

| Mode | What it is |
|---|---|
| Blocks | Heading, text, image, button, card, two columns, quote, social links and divider, in any order. Drag a block by its handle or move it with the arrows. Text takes `**bold**`, `*italic*`, `[words](https://address)` and lists |
| Own HTML | Your ready-made markup. An unsubscribe line is appended unless the markup has `{{unsubscribe}}` |

**Start from a layout** puts a ready set of blocks in place: news, digest, launch, welcome or offer. The blocks hold hints on what to write where; links stay empty until you fill them in, so nothing made-up goes out.

**Let the assistant lay it out** takes a few words on what the issue is about and builds the subject, the preview line and the blocks with the assistant you set up in **Settings → Assistant**. It never invents links, prices or dates: check the words and fill in the addresses. Both replace the blocks of the email, and ask first when there are any.

Set the subject and the preview line that mail apps show next to it. The preview shows the email as a subscriber sees it, on a phone or a desktop, and sends a test to yourself.

Variables fill in per subscriber: `{{name}}`, `{{name|friend}}` with a fallback, `{{first_name}}`, `{{email}}`, custom fields as `{{city}}`, and `{{unsubscribe}}`.

The list's header image and button colour are set in the list settings.

## Who gets it

**Audience** is everyone subscribed, or only those with any of the tags you name, or those who read within some days, or the opposite: those silent for some days.

## Sending

**Send now** shows how many people will get it and asks first: what is sent cannot be recalled. **Schedule** picks a time. **Emails per hour** spreads the sending, because mail providers throttle anyone who sends everything at once.

An issue pauses itself when too many emails bounce or people complain, or when the sending server keeps refusing; you get a notification. Clean the list and **Resume**.

A queued or sent issue cannot be edited; **Duplicate** copies it into a new draft.

## Results

For each issue: sent, opened, clicked, unsubscribed, bounced and complaints, and clicks per link. Opens are an estimate, since some mail apps open emails by themselves and others never load images; clicks can be trusted. Turn **Count opens** and **Count link clicks** off to send the email exactly as written.
