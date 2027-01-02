# Sync: what is stored on the relays

What today's app writes and expects, so that the new app can share an account with it. Data only: names between `quotes` are field names and addresses as they stand on the relay. How it must behave is in sync.md, deletes.md and groups.md; if this file and those disagree on behaviour, they win.

"Recorded" means there is a real example in `app/chat-protocol/tests/fixtures/`: **R1** is `phantomchat-recorded.json`, **R2** is `phantomchat-recorded-sync.json`. "Read" means it was only read in the old app's code.

## 1. What all records share

- Nostr kind 30078, written by the account's own key. A relay keeps one event per kind, author and `d` label, the newest.
- The content is JSON text, encrypted with NIP-44 version 2 from the account's key to that same key.
- NIP-44 refuses a text over 65,535 bytes.
- When several relays answer, take the newest by `created_at` for one address. "No relay answered" is an error, never "nothing there". Only an answer "nothing" from at least one relay counts as empty.
- What cannot be decrypted, is no JSON, or has an unknown `version` counts as unreadable. Unreadable is not empty: do not use it, and do not write over it.

| `d` | `t` | `version` | Holds | Example |
|---|---|---|---|---|
| `phantomchat.chat/contacts` | none | writes 2, reads 1 and 2 | contacts and deleted contacts | R1 `sync-contacts`, `sync-contacts-deleted` |
| `phantomchat.chat/groups` | none | writes 2, reads 1 and 2 | groups and tasks, also deleted ones | R1 `sync-groups`, `sync-groups-deleted` |
| `phantomchat.chat/read-state` | none | 1 | how far each chat was read | R1 `sync-read-state` |
| `phantomchat.chat/read-state/shard/<n>` | `phantomchat.chat/read-state` | 1 | the same, in parts | read |
| `phantomchat.chat/catalog-v1/<device>/<n>` | `phantomchat.chat/catalog-v1` | 1 | folders, archive, and the groups again | R1 `sync-catalog`, R2 `own-folder*`, `sync-catalog-second-device` |
| `phantomchat.chat/folders` | none | 1 | folders, old way; only read once, never written any more | read |

`phantomchat-p2p` is also kind 30078, but it is a phantom's offer of a direct connection and no part of sync.

## 2. Contacts, groups and read state

`{"version": 2, "items": {"<id>": entry}}`. An entry:

| Field | Meaning |
|---|---|
| `id` | the same as its key in `items`; otherwise the entry is dropped |
| `updatedAt` | **seconds**, last change |
| `data` | the contact, group or read position. Missing in a deleted entry, required in a live one |
| `deleted` | `true` for a deleted entry |
| `deliberateAddAt` | **seconds**, last time a person added this on purpose. May be missing |

One bad entry is dropped; the others are used.

**Putting two copies together** (contacts and groups). An id that only one copy has is kept. Absence never deletes. For an id in both:

1. Both deleted: the highest `updatedAt`.
2. One deleted: the delete wins, unless the live one has a `deliberateAddAt` **greater than** the `updatedAt` of the delete. A newer `updatedAt` alone never brings something back, and equal is not greater.
3. Both live: the highest `updatedAt`. If equal, compare the `data` as text, with the fields of every object sorted by name and without spaces; the greater text wins (compared by UTF-16 unit). The result always gets the highest `deliberateAddAt` of the two.

Deleted entries are kept for ever.

**Writing.** Read all relays, put it together with what this device has, write the result if it differs, then read back and check it. If reading fails, do not write. A record with version 1 is rewritten as version 2 even if nothing else changed; today's app then knows that version 1 apps cannot spoil it.

## 2a. Contacts

The id is the contact's public key (hex). `data`:

| Field | Meaning |
|---|---|
| `pubkey` | the same key |
| `displayName` | the shown name; may be missing |
| `addedAt` | **milliseconds** |

The record does not say whether a person typed the name (SYN-016), nor the contact's type, mute, pin or "marked as unread" (SYN-001). See section 7.

Everything goes in one event. Above 65,535 bytes the old app silently stops (SYN-021).

## 2b. Groups and tasks

The id is the group's id: 96 hex characters, of which the first 64 are the admin's public key at the start. An old-style id has 32 (section 5). `data`:

| Field | Meaning |
|---|---|
| `groupId`, `name`, `description`, `avatar` | the last two may be missing |
| `adminPubkey`, `members` | who is admin **now**, and all members including the admin |
| `kind` | `session` for a task, `group` or missing for a group |
| `peerId` | number derived from the id, see section 4 |
| `createdAt`, `updatedAt` | **milliseconds** |
| `deliberateAddAt` | **milliseconds** here, seconds in the entry around it. The one in the entry counts |
| `infoUpdatedAt` | `{"name", "description", "avatar"}`: **seconds** of the last real change of each |
| `archivedAt` | **milliseconds**; `0` = taken out of the archive on purpose |
| `archiveUpdatedAt` | **milliseconds**, last time someone archived or unarchived |
| `catalogArchiveRevision` | the revision of that press in the catalog, section 3 |
| `pinnedAt`, `unreadMarkAt` | **milliseconds**; `0` = switched off on purpose |
| `autoName` | the last name a task got automatically (its first message, or a phantom's request) |
| `supersededGroupIds`, `reboundAt` | the old-style ids this group replaces, and when (**seconds**), section 5 |
| `tags` | only in old records: `["session"]` means a task |
| `adminProofs` | **new, unknown to today's app**: how the group came to its admin of now, see below |
| `adminIsSaid` | **new, unknown to today's app**: `true` if this account knows only from who invited it that they are admin (GRP-047). Any proof wins from that. Otherwise it is missing |

On top of the rules above, for two live copies:

- `name`, `description` and `avatar`: each from the copy with the highest `infoUpdatedAt` for that field. Missing counts as 0; equal keeps the winner's.
- Archive: from the copy with the highest `catalogArchiveRevision`. A copy that has one beats a copy that has none. If neither has one, but at least one has `archiveUpdatedAt`: the highest of `archiveUpdatedAt` and `archivedAt`.
- A missing `archivedAt`, `pinnedAt` or `unreadMarkAt` means "I do not know", never "off". Keep your own. Always write `0` for off, do not leave it out.
- Once a task, always a task, if any copy says so (`kind`, `tags`, or the range of `peerId`).

A field you do not know must survive: keep it and write it back.

**`adminProofs`** (GRP-046) is new. Today's app never hands a group over and does not know the field. The id of a group names only its first admin, so a new member could not check an invitation from a later one. The field is a list with one signed event for each time the group got another admin, the oldest first. It is missing if that never happened. The event:

| Field | Meaning |
|---|---|
| `kind` | 78 (data of one app, NIP-78) |
| `pubkey`, `sig` | of the admin who hands over |
| `content` | the group's id |
| `tags` of a hand-over | `[["p", "<public key of the new admin>"], ["after", "<id of the event before it in the list>"]]`. `after` is empty in the first one. And `["at", "<milliseconds>"]`, the date of the hand-over |
| `tags` of a leaving | `[["left", "<milliseconds>"], ["p", "<who is admin next>"], ["after", "<id>"]]`. `left` is the same moment as the date of the leaving (`group_leave`) |
| `created_at` | **seconds**, when |

- Everybody who leaves signs such an event, because they may have been made admin and not know it. `p` is the lowest key of the others they know, and `after` the last event they know. So for a leaving, `after` may name an earlier one than the last in the list, if none since then is signed by who leaves and it is not older than the last one.
- The first is signed by the key at the start of the group's id, each next one by the admin whom the one before names. Who the last one names is admin. Where a signature, a group id, an `after` or a name is wrong, the list ends.
- An admin who leaves with today's app signs nothing. Who is admin then (GRP-047) can still hand over, and the event names the last one in the list. It proves nothing to somebody who is not in the group, because its signer is not the one whom the event before names.
- If two name the same one before them, a member keeps the first they got. But one by who was named wins from one by who was not.

Today's app does not know these fields. It keeps `adminProofs` and `adminIsSaid` in the record of the group and writes them back, and ignores `proof` in a message. The event is never sent to a relay by itself. It is only inside other things: in this field, in the field of the same name of an invitation (`group_create`), and as `proof` in the message that hands over (`group_admin_transfer`) or says that somebody left (`group_leave`), and in the one in which an admin passes on that somebody left (`group_remove_member`). Any member can also pass it on by itself, as `{"type": "group_signed", "groupId": "<id>", "proof": <the event>}`. That counts as if the signer had sent it then. Today's app ignores a type it does not know. All of these are encrypted messages to the members.

**Who got a change of a group.** Today's app writes a change, an edit, a delete or a reaction in a group once for each reader: each is a message of its own, and its only `p` label is that reader. So it does not say who else got it. This app writes it once, with a `p` label for everybody who gets it, and adds the label `["named", "all"]`, which says so. Today's app ignores that label. Without it, a change counts as sent to all members whom its writer knew, and only a leaving is passed on. A text needs no label: both apps name all readers in it.

**When each member was added.** An invitation (`group_create`) from this app has a new field `addedAt`: `{"<public key>": <milliseconds>}`, when each member was added last, as far as its sender knows. Who it is not known of is not in it. Its sender may not know that somebody has left. If a leaving comes that is from before the invitation, it counts if it is not from before that date. Without the date it does not count, because they may have been added again. Today's app ignores the field.

**An older message that was edited.** In the older messages for a new member (`group_history_backfill`) the `payload` of each has the text as it is now. New: `editedAt` in there, in **milliseconds**, if it was edited. Today's app ignores it.

## 2c. Read state

The id is the chat: for a direct chat both public keys, the lowest first, with `:` between them; for a group `group:<group id>`. `data` is `{"lastReadMid": number}`, the position of the last read message (section 4). `updatedAt` is 0 and means nothing.

- The highest position wins, always. Nothing is ever deleted here; an entry marked as deleted is dropped.
- Up to 24,000 bytes it is one event at the plain address. Above that the entries are sorted by id and divided over parts of at most 24,000 bytes, at `/shard/0`, `/shard/1` and so on (at most 64), each with the `t` label.
- **Always read the plain address and all parts** and put them together. Old parts stay behind when there are fewer later; that does no harm because the highest wins.
- Reading asks for at most 500 parts. If that many come back, treat it as a failed read.

## 3. The catalog: folders, archive and groups

Each device writes only under its own `<device>`, a random UUID it keeps. All devices together are the truth, so read every event with the `t` label from the own key (at most 1000; if that many come back it is a failed read) and check the signatures.

`{"version": 1, "items": {"<key>": {"revision": {"counter": 7, "device": "<device>"}, "value": ...}}}`. A deleted entry has `"deleted": true` and no `value`.

**Which one wins, per key.** The highest `counter`; if equal, the greatest `device` compared as text; if equal too, the greatest entry as text (sorted fields, as in section 2). Exception: for `roster:` the two values are also put together with the rules for groups, so a deleted group stays deleted whatever the revision.

**A change by a person** gets the highest counter seen anywhere plus 1, and the own device id. A change never leaves out the key: deleting is `deleted`.

**Counter 0** is for what was there before the catalog: `device` is `legacy-` and a time in **seconds** of 16 digits for folders (the time of the last change there), in **milliseconds** for `archive:`. A new device that only has the standard folders writes `legacy-0000000000000000`, so it wins from nobody. A real change always wins from it.

| Key | Value |
|---|---|
| `folder:system-<id>` | a fixed folder |
| `folder:<uuid>` | a folder someone made; `folder:legacy-<id>` for one from before the catalog |
| `member:<folder>:<bucket>:<peerId>` | one chat in such a folder. `bucket` is `include`, `exclude` or `pinned`. A pinned chat has an entry for `include` too |
| `order:folders` | folder names (the part after `folder:`) from top to bottom |
| `order:pins:<folder>` | numbers of the pinned chats, from top to bottom |
| `archive:<group id>` | `{"groupId", "archivedAt", "archiveUpdatedAt"}`, **milliseconds**, `archivedAt` 0 = not archived. Only for groups and tasks |
| `roster:<group id>` | the whole entry from the groups record of section 2 |

**Folder** value: `{"_": "dialogFilter", "pFlags": {}, "id": 5, "title": {"_": "textWithEntities", "text": "Harbour", "entities": []}, "catalogId": "<uuid>"}`. `pFlags` may hold these switches, only when `true`: `contacts`, `non_contacts`, `groups`, `broadcasts`, `bots`, `exclude_muted`, `exclude_read`, `exclude_archived`, `exclude_unarchived`. An icon is `emoticon`, a colour is `color`. Keep what you do not know.

- Fixed folders: 0 chats, 1 archive, 3 groups, 4 tasks. Their `id` and name in the key must match, they have no `member` or `order:pins` entries, and only `title.text` matters. Standard names, that nobody chose: empty, `Groups`, `Sessions`, and from older versions `Code`, `Session` and anything that starts with `LANGPACK:`.
- Own folders have an `id` from 5. Two folders with the same `id` are still two folders: the name in the key counts, `id` is only a number to show them by.
- `catalogId` must be equal to the name in the key, unless that starts with `legacy-`.

**Member** value: `{"folder", "bucket", "peerId", "peer"}`, the first three equal to the key. `peer` for a person is `{"_": "inputPeerUser", "user_id": <peerId>, "access_hash": "0"}`; for a group or task `{"_": "inputPeerChat", "chat_id": <peerId without the minus>}`.

The number is all there is: it does not say which contact it is. Work out the number of every contact and group you know and compare. Keep an entry that matches nothing: the contact may arrive later.

**One bad entry spoils the whole event**, and in the old app one bad event stops all catalog sync on all devices. So write strictly: only the keys above, required fields always there, a group id of 32 to 96 characters `0-9a-f`, 64 for a public key.

**Parts.** Sort by key, fill parts up to about 24,000 bytes, number them from 0. After writing, read back and compare. `created_at` must go up with every write, by at least one second, also if the clock stands still.

- Old app: a second device sends `order:folders` as its own change right after its first sign-in, with the archive moved up, without anyone touching it (R2 `sync-catalog-second-device`). The new app must not do that.
- Old app: parts with a higher number stay behind when there are fewer later. They only hold older facts.

**Archive and groups are in two places**, the catalog and the groups record. Today's app writes both at every change. Do the same as long as today's app is in use, with the same `catalogArchiveRevision` in the group.

## 4. Numbers made from keys and ids

`H(x)` is the first 8 bytes of SHA-256 over the bytes of x (hex decoded), read as an unsigned big-endian number.

| Number | How |
|---|---|
| person | `10^15 + H(public key) mod 9*10^15` |
| group | `-(2*10^15 + H(id) mod 9*10^15)` |
| task | `-(12*10^15 + H(id) mod 9*10^15)` |
| old-style id | the same, but H over the first 8 bytes of the id only |

These are JavaScript numbers. Above 2^53 (some people, many groups, all tasks) they are rounded to the nearest value a 64-bit float can hold, ties to even. Calculate exactly, then convert to such a float and back.

**Position of a message** (`lastReadMid`), from the `created_at` of the message in seconds:

- direct chat, message with an `ms` label: `seconds * 10^6 + ms * 1000 + H(message id) mod 1000`
- direct chat without that label, and **every group and task message**: `seconds * 10^6 + H(message id) mod 10^6`

The message id is the id of the inner message, the same on all devices. It is hex decoded before hashing, in direct chats and groups alike. An id that is not hex, such as the mark for an added contact (`contact-init-` and the public key), is hashed as text. For a file a sender's own device may write `seconds * 10^6 + ms * 1000 + a small counter`, and adding a contact also makes a position. So a position does not have to belong to a message you have. Compare it as a number with the positions of the messages: everything up to it is read.

## 5. Groups with an old-style id

Made before October 2026 (GRP-084). The id is 32 hex characters and does not contain the admin's key. Records and messages look the same otherwise: R2 `old-group-text`, `old-group-text-back`, `sync-old-groups`.

When the admin opens today's app, it gives the group a new id by itself:

1. The members get a "make a group" message with the new id and `supersedesGroupId`, the old one (R2 `old-group-upgrade`).
2. In the groups record the new group has `supersededGroupIds` with the old id, and **the old id is marked as deleted** (R2 `sync-old-group-upgraded`).

That mark does not mean a person deleted the group. The new app keeps the history (GRP-084), so: an old-style id that is deleted, while a live group **with the same admin key at the start of its id as the admin of the old one** names it in `supersededGroupIds`, was replaced and not deleted. If both records do not arrive together, wait for a complete read before removing anything. Without such a group it is a real delete.

## 6. Between the own devices, not stored for reading later

These are ordinary encrypted messages (kind 1059) from the account to itself. They are never shown.

**Look now** (R1 `sync-nudge`). Labels `["phantomchat-sync-nudge", "contacts"]` and `["control", "true"]`, content `{"type": "phantomchat-sync-nudge", "domain": "contacts", "deviceId": "<random>"}`. `domain` is `contacts` or `groups`, the same in both places. Ignore your own `deviceId`, and one older than ten minutes. Sent after contacts or groups were written and read back. There is none for read state and folders: the old app looks at folders every 15 seconds.

**Filling gaps in a direct chat**, all with `timestamp` in milliseconds. `deviceId` is a new random UUID at every start. `conv` is the chat as in read state. Ignore your own, and anything older than two minutes; an answer meant for you counts at any age.

| `type` | Fields | Example |
|---|---|---|
| `device-digest` | `deviceId`, `conv`, `count`, `latestId` | R1 `device-digest` |
| `device-sync-req` | `deviceId`, `targetId` (empty: any device), `conv`, `haveIds`; for only the last ones `recentOnly: true` and `limit` (25) | R2 `device-sync-request`, `device-sync-request-all` |
| `device-sync-res` | `deviceId`, `targetId`, `conv`, `rows`, `seq` from 0, `last` | R2 `device-sync-answer`, `device-sync-answer-empty` |

At most the newest 500 messages, 25 per answer, oldest first. Nothing to send is still answered, with no rows and `last: true`. A row: `eventId` (message id), `conversationId`, `senderPubkey`, `content`, `type` (`text` or `file`), `timestamp` in **seconds**, and if known `msSlot` (the `ms` label), `deliveryState`, `isOutgoing`, `appMessageId`, `replyToMid`, `editedAt`, `fileMetadata`, `serviceType`, `servicePayload`. `haveIds` and `latestId` may hold `contact-init-<public key>`, which is a mark for "contact added" and no message. Only add what you do not have.

## 7. What has no place yet

The new app must sync more than today's (SYN-001): the mute of every chat, also of a group or task (NTF-002); pin and "marked as unread" of a direct chat; which chats were deleted, and when (DEL-010); the type of a contact; whether a name was typed; and more than about 190 contacts. Today's app reads and rewrites the contacts record without fields it does not know, and stops at a catalog key it does not know. So none of this may go in those two. It needs an address of its own, that today's app never asks for. That design is part of the PR about devices.
