# Leads and pipeline

> **Business.** Sequences are part of the Business edition. [Try it free for 14 days](/docs/admin/license#try-business) or install a license key.

## Adding people

Sequences are for people who contacted you or are your customers. **Add** takes addresses or a table, one per line, together with where these people come from: signed up on your website, wrote to you first, your customers, signed up at an event, or leads from your website's API. The source is kept with each person.

```text
editor@marketing.example.com Olga
```

```text
email,name,company
john@firm.com,John,Acme
```

or a file. Leads from your website's form can arrive by themselves over the API; see [Campaigns and leads](/docs/api/outreach).

Each person can carry **Custom fields**, one `name: value` per line, used in the emails as `{{name}}`.

## States

| State | What it means |
|---|---|
| checking address | The address is being checked before the first email |
| queued | Waiting for its turn |
| sequence running | Emails are going out |
| needs a decision | Paused until you decide, for example someone you have written to before |
| snoozed | Asked to come back later; the campaign writes again at that time |
| replied | Answered; the conversation is with you |
| agreed | Won |
| no luck | Lost, with a reason |

Every change goes into the person's **History**: emails sent, opened and clicked, replies and auto-replies, bounces, stages and deal value.

## Replies

A reply stops the sequence. It is marked by kind (interested, declined, not now, question, wrong person, asks to stop, auto-reply), by the assistant when it is connected. Open the reply or all correspondence from the person's card.

A reply that came another way, by phone or in person, is marked by hand with **Replied**.

## The pipeline

Move people through the campaign's stages, set the **Deal value** in the campaign's currency, and mark the outcome: **Agreed**, **Declined** with a reason, **Snooze**, **To the stop list**. **Funnel** shows how many people reached each stage, the reply and bounce rates, and money won and in progress.

**Download recipients as a table** exports everyone with their state.
