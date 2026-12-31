# Files, photos and voice notes

Status: first draft, needs a second reader. Not yet run against the old app.
A file is encrypted on your device and put on two or more file servers. The message carries only the address, the key and a few facts, all encrypted.
Order, ticks and history are in messages.md, forwarding is MSG-102, and media in groups is also GRP-014. Pictures of contacts are in contacts.md.

## Choosing files

### FIL-001 Chosen files wait above the text field
Picking, pasting and dropping all do the same. You see a small picture, the first image of a video, or the kind of file, with its name and a cross to remove it. Nothing goes out until you press Send.
- Bug: choosing several files opened a window for each one, and sending two or more together failed.
- Test: pick two, paste one and drop one. Four files wait. Remove one and send: three arrive.
- Sources: P303, T:phantomchat/attachment-tray, T:phantomchat/attachment-tray-wiring

### FIL-002 At most five at a time, and a file that cannot go is refused at once
The limit is 10 MB for a photo and 50 MB for a video or other file. Empty files and the same file twice are refused too. You are told which file and why; the others stay.
- Bug: none known.
- Test: choose seven files, one empty, one twice and one of 60 MB. Five good ones at most are waiting, and each refused one is named with its reason. A photo of exactly 10 MB is accepted.
- Sources: P303, T:phantomchat/composer-attachments, T:phantomchat/blossom-media

### FIL-003 A large photo is made smaller, not refused
A photo from a phone can be bigger than the limit. The app makes it smaller by itself, without an extra window. A small photo keeps its size. If you need every detail, you choose "Send as a file".
- Bug: since files wait above the text field, a photo over 10 MB is refused that could be sent before.
- Test: choose a photo of 20 MB and one of 300 KB. The first arrives smaller and sharp on a full screen, the second with the same width and height.
- Old app: nothing is made smaller. The issue about it was closed without a change.
- Sources: I304

### FIL-004 A photo does not tell where you took it
Place and camera details are removed from a photo before it is sent. With "Send as a file" nothing is changed, so the place stays in it; the app says so when you choose it for a photo.
- Bug: see below.
- Test: send a phone photo with a place in it. Save it on the other side: there is no place in it, and it is the right way up. Send it again as a file: every byte is the same, and the warning was shown.
- Old app: the photo goes out untouched, with the place.
- Sources: CODE

### FIL-005 Chosen files belong to their chat
If you open another chat and come back, they are still there, like a text you had not finished. They never move to the other chat.
- Bug: see below.
- Test: choose two files in chat A, open B: nothing waits there. Go back to A: both are there.
- Old app: the files are gone as soon as you open another chat.
- Sources: CODE, T:phantomchat/attachment-tray-wiring

## Sending

### FIL-010 Your text goes with the first file
The first file and the text are one message, so a phantom reads the question together with the photo. The text is used once, whatever fails or is removed. Other files follow in the order you chose, each as its own message.
- Bug: a phantom answered the photo before it had seen the question.
- Test: send two files with a text to a phantom. Its first answer uses the text. Repeat with the first file removed while sending: the text is on the second, once.
- Old app: a text over 1,024 characters is sent separately, after the files.
- Sources: P329, C58af21d, T:phantomchat/composer-attachments, T:phantomchat/dm-image-caption

### FIL-011 An answer with a file stays an answer
A file or voice note that you send as an answer to a message shows that message above it, for everyone.
- Bug: see below.
- Test: answer a message with only a photo, with a photo and a text, and with a voice note. All three show what they answer, in a direct chat and in a group.
- Old app: the link to the message is left out when a file or voice note is sent. Only a separate text keeps it.
- Sources: CODE

### FIL-012 After sending, the text field is empty
The text that went with a file does not come back, not in the field and not as a draft in the chat list.
- Bug: the sent text returned and the list showed it as a draft.
- Test: type for five seconds, add a photo and send. Field and list are clean, also after a restart.
- Sources: P379, I380, T:phantomchat/attachment-tray-wiring

### FIL-013 You can switch chats while files are being sent
Files and text both arrive in the chat where you pressed Send. What you had typed in the other chat stays there, unsent.
- Bug: the text of the newly opened chat was sent, and then erased.
- Test: send three large files with a text in A, open B, which has a draft. A gets all three and the text. The draft in B has not changed.
- Old app: a text that was to follow the files is dropped without a word when you switch.
- Sources: P303, T:phantomchat/attachment-tray-peer-switch

### FIL-014 Your own file shows at once
It stands in the chat before it is on a server, with its progress, and you can open or play it. One tick appears when the message is out.
- Bug: your own voice note stood there as an unknown file, or did not play until the server had it.
- Test: send a video on a slow network. It is visible and plays at once, the progress never goes back, and then there is one tick.
- Sources: P18, P88, C5ae1819, T:phantomchat/phantomchat-send-file, T:phantomchat/phantomchat-local-media, T:phantomchat/blossom-upload-progress, T:e2e/e2e-send-image

### FIL-015 One file is one message
The same item stays in place from sending until long after a restart. The address and the key are never shown as text. Two files sent in the same instant are two messages, on both sides.
- Bug: next to each sent file stood a second message full of technical text. Of several photos in one second only one was left. The number of messages in a chat went wrong.
- Test: send five photos and a voice note as fast as you can. Both sides show six, before and after a restart.
- Sources: P20, P111, I396, T:phantomchat/voice-self-echo-render, T:phantomchat/vmt-upload-completed-swap, T:phantomchat/media-shape-heal

### FIL-016 The name of a file is kept
The other person sees the name you see, and saving uses that name with its ending. A name can hold any letter; signs that are not allowed in a file name are replaced.
- Bug: see below.
- Test: send "Offerte 2027 – één.pdf" to a person, a group and a phantom. Name and size are right for all, it is saved as that name and opens. Restart and look again.
- Old app: the name is not sent. Everybody, you too, sees "file-" with a long number, without an ending (seen on the live app).
- Sources: CODE, T:e2e/e2e-send-file

## When sending fails

### FIL-020 A failed file is never lost and never looks sent
It shows that it failed, with one button to try again, also after a restart. This holds for photos, files and voice notes, in direct chats and in groups.
- Bug: a file that had failed was gone, or looked sent.
- Test: switch off the network and send a photo and a voice note, in a direct chat and in a group. Restart. All four are there, as not sent. Switch on the network: all four arrive once.
- Old app: in a group a failed voice note is gone and the button does nothing. In a direct chat it is kept, but after a restart you do not see it.
- Sources: I86, I89, P105, P18, T:phantomchat/voice-upload-queue

### FIL-021 Trying again never sends it twice
The app tries again by itself, first quickly, then with longer pauses, and when the network returns. Pressing the button starts the same attempt sooner; it does not start a second one.
- Bug: see below.
- Test: let the servers fail, press "try again" five times, and let the network return at the same moment. The other side gets the file once.
- Old app: a failed file waits in a hidden list and is also still above the text field. If you send it again, it goes out twice.
- Sources: P105, T:phantomchat/voice-upload-queue, CODE

### FIL-022 The app does not give up without telling you
As long as a file is not sent and not removed by you, the chat shows it.
- Bug: see below.
- Test: let the servers fail for a day. The file still shows as not sent, and one press sends it when they are back.
- Old app: after ten attempts it stops, says nothing, and keeps the file for ever.
- Sources: CODE

### FIL-023 If one of several files fails, the rest waits
Files before it are sent. That file and the ones after it stay above the text field, marked, and keep their order, the message they answer, and a sending time or silent sending if you chose one. The text goes with the first one that succeeds.
- Bug: after a failure, trying again sent the answer as a loose message and a planned message at once.
- Test: let the second of three files fail, as an answer. Try again: two and three arrive in order, both as an answer, and the text is there once.
- Sources: P303, I339, T:phantomchat/composer-batch-retry-state, T:phantomchat/attachment-tray

### FIL-024 You can stop a file that is being sent
A cross on the progress stops it on all servers. No message goes out.
- Bug: none known.
- Test: stop a file at half. The other side gets nothing, and it does not start again after a restart.
- Old app: there is no way to stop.
- Sources: T:phantomchat/phantomchat-send-file, T:phantomchat/blossom-upload-progress, CODE

## File servers

### FIL-030 Nobody else can read a file
It is encrypted on your device with a new key for every file. A server only sees unreadable data and its size.
- Bug: none known.
- Test: send the same photo twice. What is on the servers differs and is not a photo. Change one byte: the app refuses the file.
- Sources: Cbe2f720, T:phantomchat/file-crypto, T:phantomchat/blossom-media

### FIL-031 A file is on at least two servers
It is sent to two at the same time. If one fails, the app takes the next on the list until two have it. One of the two is our own server when it works (FIL-034). One is enough to send the message; the second is then added as soon as possible.
- Bug: with a file on one server, one failure made a voice note silent for ever.
- Test: switch off the first two servers of the list. The file is sent through the others and is on two.
- Old app: only the first two are ever tried. If both are down, sending fails while four others work.
- Sources: I86, P88, T:phantomchat/blossom-upload, T:phantomchat/blossom-upload-progress

### FIL-032 The receiver looks everywhere
First the addresses in the message, then every known server. Each copy is checked, and a damaged one is skipped.
- Bug: one server that was down made the file unreachable, though another had it.
- Test: let the first server give an error and the second a damaged copy. The file opens from the third.
- Sources: I86, P88, T:phantomchat/phantomchat-file-fetch

### FIL-033 The list of file servers can change without an update
App and phantoms use one published list, and the app looks for a new one every hour. If that fails, it goes on with the last good list, or the one that came with the app. Only secure addresses are used.
- Bug: none known.
- Test: publish another order: a running app uses it within an hour. Then publish a damaged list: nothing changes.
- Sources: P88, T:phantomchat/blossom-servers

### FIL-034 A file you have seen stays on your device
You can open it again without a network, after a restart too. The app keeps up to 2 GB on a computer and 500 MB on a phone. Above that, or when the device runs short of space, the ones you opened longest ago go first. Our own server keeps every file for at least a year; other servers may delete them at any time.
- Bug: see below.
- Test: receive a photo and a voice note, open them, restart without a network. Both open. Go over the limit: the ones opened longest ago go, and are fetched again when you open them. On our own server, a file of 364 days old is still there.
- Old app: this is only done for files you sent, the last 200. What you received is fetched again after every restart, and is gone when the servers no longer have it.
- Sources: T:phantomchat/phantomchat-local-media, CODE

### FIL-035 Deleting a message deletes its file
The copy on your device goes at once. The app also asks the servers to remove theirs, if it was your file. No other message may lose its file by this.
- Bug: see below.
- Test: send a photo, forward it, and delete the first message. The device has no readable copy of the first, and the forwarded one still opens.
- Old app: the readable copy stays on your device until you log out, and the servers are never asked.
- Sources: CODE

## In the chat

### FIL-040 Each kind of file shows as what it is
The sender's app says whether it is a photo, video, voice note or other file, and that decides. Without it, the app looks at the kind of data. The two sides see the same.
- Bug: voice notes appeared as "Unknown file", and photos as a file.
- Test: send one of each, from the app and from a phantom, also with the kind of data unknown. All look right on both sides.
- Sources: P7, P418, T:phantomchat/voice-media-classification

### FIL-041 A photo or player never becomes an empty bubble
The file stays visible after a restart, a chat switch, a new tick, a search, and when old messages arrive again. A message that was stored badly in the past is repaired when it is shown.
- Bug: after every restart photos and voice notes were empty shells, though nothing was lost.
- Test: with ten photos and voice notes in a chat, restart twice, let ticks come in, search and go back. All ten are there.
- Sources: P201, I200, R:agents-13, T:phantomchat/media-clobber-guard, T:phantomchat/media-shape-heal

### FIL-042 A photo keeps its place while it loads
Its size is known before it is there, so the messages around it do not jump. Without a size it gets a square place.
- Bug: a photo without a size became tiny or looked like a file.
- Test: open a chat with twenty photos on a slow network. Nothing moves while they appear.
- Sources: P303, T:phantomchat/voice-media-classification, T:phantomchat/composer-attachments

### FIL-043 If a file cannot be fetched, you see that and can try again
The bubble says so and has a button. It does not try without end.
- Bug: a player that did nothing.
- Test: switch off all file servers and open a new photo and a voice note. Both say it failed. Switch them on and press: both open.
- Sources: I86, CODE

### FIL-044 A file that can reveal you gives a warning
Some files, such as a drawing in the SVG format, can contact another computer when you open them. The app tells you when you save one. It never opens such a file inside a chat.
- Bug: none known.
- Test: receive an SVG file that loads something from a test server. Nothing reaches that server while it is in the chat, and saving shows the warning.
- Sources: CODE

### FIL-045 You can open and save what you receive
A photo or video opens large, and you can go to the next one in the chat. Every file can be saved, one or several at once.
- Bug: none known.
- Test: open the second of three photos, go forward and back, and save it. Select three files and save them together.
- Sources: CODE

## Recording a voice note

### FIL-050 The microphone is there when the text field is empty
Press it to start and press Send to send. You see the time run and the button move with your voice. The other side sees "recording" (REL-083). What was playing stops first.
- Bug: none known.
- Test: record ten seconds while a voice note plays. It stops, the time runs, and the other side gets ten seconds.
- Sources: CODE, T:e2e/e2e-send-voice

### FIL-051 You do not lose a recording by accident
Clicking elsewhere or going back asks first whether you want to throw it away. A recording under half a second is not sent.
- Bug: none known.
- Test: record, click on another chat, choose "continue" and send: it arrives whole in the first chat. Tap the microphone twice quickly: nothing is sent.
- Sources: CODE

### FIL-052 Without a microphone you are told why
If you refused access, or another program uses it, the app says so and the text field works on.
- Bug: none known.
- Test: refuse access, and take the microphone away. Each gives a clear text, and you can type and send.
- Sources: CODE

## Playing a voice note

### FIL-060 It shows its length and its shape
The bars follow the sound, for every kind of sound file and every sender. If the sender did not give them, the app works them out itself.
- Bug: a phantom's voice note was a flat line of 0:00. In groups your own had no bars, and after a restart it became a plain file.
- Test: send voice notes from the app and from phantoms with different voices, in a direct chat and a group. All have bars and the right length, before and after a restart.
- Sources: P176, P177, P418, T:phantomchat/voice-decode, T:phantomchat/voice-media-classification, T:phantomchat/voice-waveform-wire

### FIL-061 A chat full of voice notes opens smoothly
Working out bars is done once for each voice note, one after the other, and never holds up the app. The result is kept. If it fails or the note is over 8 MB, it still plays.
- Bug: after a restart the whole app froze while it fetched and worked out every voice note again.
- Test: open a chat with 200 voice notes on a slow phone and scroll. It stays smooth. Restart: nothing is fetched again for the bars.
- Sources: P178, T:phantomchat/voice-decode

### FIL-062 After one voice note the next one plays, down to the last
It plays the one you chose and those below it, in order, and then stops. It never goes to one above, and never starts again at the top. Voice notes that came in later count too.
- Bug: it went on with the oldest and never stopped. Later it played only one when new ones had come in.
- Test: with fifteen voice notes, start the second: 2 to 15 play and it stops. Let three more arrive and start the last old one: it and the three play.
- Sources: I231, P232, P251, T:phantomchat/voice-playback-queue, T:e2e/e2e-voice-autoadvance-direction

### FIL-063 You control it from anywhere in the app
While one plays, a bar on top shows who is speaking, with pause, speed and volume, also in another chat. The speed you choose is remembered. Only one thing plays at a time.
- Bug: none known.
- Test: start a voice note, choose a higher speed, open another chat and pause from the bar. Start another: it plays at that speed.
- Sources: CODE

### FIL-064 There is no button that cannot work
The app does not turn speech into text, so it has no button for it.
- Bug: a button on every voice note asked you to buy a Premium subscription that does not exist.
- Test: look at voice notes and videos in a direct chat and a group: no such button, and nothing asks for a subscription.
- Sources: P7

## Questions for the principal

None. The principal decided on 2026-12-31: photos are made smaller and lose their place, "Send as a file" changes nothing (FIL-003, FIL-004); files stay on the device up to a limit, and at least a year on our own server (FIL-034).
