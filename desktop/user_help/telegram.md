# Telegram

Aworkit can talk to you on Telegram. There are two separate bots, and you only
need the first one:

| | System bot | Resident bot |
| --- | --- | --- |
| Where it is configured | **Settings → Telegram** | **Resident panel → Telegram** |
| Direction | out only | both ways |
| What it carries | Aworkit notifications, the stop notice of a Resident that has no bot, and the `notify` tool | that one Resident's conversation |

A Resident bot always wins for its own Resident, so the same failure is never
sent twice.

## Create a bot

1. Open [@BotFather](https://t.me/BotFather) in Telegram and send `/newbot`.
2. Choose a name and a username. BotFather answers with a token like
   `123456789:AAH...`.
3. In Aworkit open **Settings → Telegram**, paste the token, press **Verify**.
   Aworkit calls `getMe` and shows the bot's `@username`, which is how you know
   the right bot is connected.
4. Press **Connect Telegram**. Aworkit shows a six-digit code. Send
   `/start <code>` to the bot. The code is single-use and expires after ten
   minutes.

Every bot needs its own token. Telegram allows exactly one program to read a
bot's messages, so a token already used by another tool (including another
Aworkit install) will stop that tool when Aworkit starts polling it.

## What arrives

- **Resident messages.** When a pass settles, its answer is sent to the chat
  that asked, or to the paired chat for a timer wake. Long answers are split at
  Telegram's 4096-character bound; a code fence is never left open.
- **Stop notices.** When a Resident pauses itself (provider failure, bad
  configuration, daily budget), you get the reason and the command that lifts
  it.
- **`notify`.** A chat agent with the `notify` tool selected can send one-way
  messages to the notification chat. The tool cannot address any other chat.

## What you can send

- **A message.** Admitted to that Resident's queue immediately; the next pass
  answers. Two messages in a row are two prompts, never one superseding the
  other.
- **A photo.** Downloaded (up to 20 MB), validated and attached to the prompt
  exactly like a pasted picture, provided the model in the workflow supports
  images.
- **`/status`** — state and how many messages are waiting.
- **`/pause`** and **`/resume`** — the same transitions as the desktop controls.
- **`/help`** — the short command list.

An unpaired Telegram account is ignored silently. The bot does not answer
strangers.

## Telegram limits Aworkit respects

| Limit | Value |
| --- | --- |
| One message of text | 4096 characters after parsing |
| A photo caption | 1024 characters |
| A bot may download | 20 MB per file |
| One chat | about one message per second |
| One bot | about thirty messages per second |
| Update retention | 24 hours |

Aworkit queues every outbound message durably and drains it at those rates, so
an alert written while the network is down is delivered when it returns. A `429`
answer is honoured with Telegram's own `retry_after`. A rejected token stops the
bot and is reported in Settings instead of retrying forever.

## Privacy

The bot token is written to the operating system's credential store, never to
the settings document, the chat history or a log line. A transport error is
redacted before it is stored or shown. Message text and photos are handled by
Telegram — that is the point of the feature — so do not send what you would not
put in that chat.

## Troubleshooting

| Symptom | Cause |
| --- | --- |
| `Unauthorized` after Verify | The token was revoked or copied with a missing character. Create a new token with BotFather. |
| `409 Conflict` | Another program is reading the same bot. Stop it, or use a dedicated bot. |
| Pairing code does nothing | The code expired (ten minutes) or the message went to a different bot. Press Connect Telegram again. |
| No reply to a message | The Resident is paused or finished; send `/status`. |
| A photo is refused | It is larger than 20 MB, or the workflow's model has no image support. |
