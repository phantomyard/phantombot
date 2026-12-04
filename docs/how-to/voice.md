# Configure voice

Voice support covers speech-to-text for incoming audio and text-to-speech for
replies. Configure the provider interactively:

```bash
phantombot voice
```

The current setup supports ElevenLabs and OpenAI-compatible audio providers.
Provider credentials are stored in the persona's encrypted vault and validated
before the configuration is saved.

Reply format mirrors the latest user message by default: voice in receives
voice out, and text in receives text out. A voice reply speaks only the
answer: no progress bubbles are sent while tools run, and any "checking your
calendar…" line the model writes before a tool call is dropped rather than read
aloud.

On PhantomChat this also applies in group chats: the spoken reply is posted
into the group. In a group with several phantoms, only the one replying speaks.

A voice reply is one voice note: the final answer only, split into more notes
only when it is over the speech limit (~4,000 characters). In a PhantomChat
group, the part of a reply that @mentions anyone other than the asker is sent
as text after the note, so the handoff still wakes them. The old
`voice_max_sentences` setting (`PHANTOMBOT_TELEGRAM_VOICE_MAX_SENTENCES`) is
retired; a leftover key is ignored.

A conversation can temporarily override that behavior:

```bash
phantombot reply-mode text
phantombot reply-mode voice
phantombot reply-mode default
```

The override is scoped to the conversation and expires after idle time. Reply
language follows the language of the user's latest message; documents, tool
output, quoted messages, and retrieved memory do not choose it.
