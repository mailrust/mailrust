# Writing assistant

The assistant writes and fixes emails, sums up long threads, translates and finds emails by a question in plain words. It works with an AI service you choose and your own key.

## Connect it

Under **Settings → Assistant**, pick a service, paste its API key and choose a model:

| Service | |
|---|---|
| Anthropic, OpenAI, Gemini, xAI, DeepSeek, Mistral, Groq, OpenRouter | With your key from the service |
| Your own service | Anything that speaks the OpenAI API: a local model, a company gateway; give its address |

mailrust checks the key with a test request before it saves it, stores it encrypted and never shows it again. An administrator can also hand out keys with [`mailrust assist`](/docs/running/cli#give-someone-the-writing-assistant).

## In the editor

| Action | What it does |
|---|---|
| Write | Drafts the email from a few words: "decline politely, offer a call on Thursday" |
| Suggest replies | Offers short replies to pick and finish |
| Improve, Shorter, More formal, Friendlier | Reworks what you typed |
| Check for mistakes | Proposes fixes one by one: **Accept**, **Skip** or **Accept all** |
| Fix mistakes only | Corrects without rewording |
| Translate | Into English, or into the language of your interface |
| Suggest how to continue while typing | Shows a continuation after the cursor; `Tab` accepts it |

**Put it back** returns your own text.

## In the mail

| Action | What it does |
|---|---|
| In brief | A summary of one email |
| Whole thread | A summary of the conversation |
| Translate | The email in your language |
| What needs action? | On **Today**: what in the last few days waits for you |
| Ask the assistant about your mail | Finds emails by a question in plain words |

## What goes to the service

Only what the action needs: the email you summarise or reply to, or your own text. When it reworks your text, the original email is not sent; your signature and quoted replies never are.
