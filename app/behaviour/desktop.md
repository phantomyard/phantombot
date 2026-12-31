# The desktop app

What Phantomyard Desktop does beyond the browser. Provider contacts are in
`contacts.md` (CNT-030 and on) and notifications in `notifications.md`. The part of the
app around the screens, which already exists in this repo, delivers much of this;
the entries say what a person must notice.

## The app on your computer

### DSK-001 It is called Phantomyard Desktop everywhere
The window, the menu, the tray and the list of running programs show that name and icon.
- Bug: other programs showed a different name than the app itself.
- Test: look in all these places on Windows, macOS and Linux.
- Sources: P414, P492, T:e2e/e2e-desktop-name

### DSK-002 Closing the window keeps it running
The app goes to the tray and keeps receiving. "Quit" really stops it. Both this and starting with the computer are on at first and can be switched off. Where there is no tray, closing the window stops the app and that setting is not shown.
- Bug: none known.
- Test: close the window and let a contact write: there is a notification. Quit: the program is gone. On Linux without a tray the setting is absent.
- Sources: P458, T:phantomchat/desktop-presence-rows

### DSK-003 Starting with the computer is quiet
After you log in the app is in the tray, without a window. Starting it by hand shows the window. A second start brings the first window to the front.
- Bug: none known.
- Test: restart the computer, and then start the app twice by hand. There is one window.
- Sources: P458, T:phantomchat/desktop-presence-rows

### DSK-004 It starts without a network and keeps its screens up to date
Without a network the app opens as it was. New screens arrive by themselves, without a new installation.
- Bug: none known.
- Test: start without a network after one normal start. All screens open.
- Sources: P349, I357, I356

### DSK-005 Pictures and moving stickers work as in the browser
Copying, pasting and dropping text and pictures works, and so do animations, microphone and camera.
- Bug: pasting a picture did nothing on Windows, copying failed silently, and animations were blocked.
- Test: do each of these on Windows, macOS and Linux.
- Sources: I215, P216, P153, P258, I247

### DSK-006 It does not freeze
It stays usable after a night of sleep and hours in the background. If it does stop, the log says why.
- Bug: the app froze at random and after standing still.
- Test: let it run for a night with sleep in between, then open five chats. Each opens within a second.
- Sources: I243, I244, P245, I246

## Permission

### DSK-010 The app asks before it uses a device
Microphone, camera, screen, place and such are asked for the first time, by the app itself: allow, always allow or deny. Closing the question means no. Copying and pasting is never asked. Pages other than the app itself get nothing.
- Bug: at first everything was refused without a word, so the microphone did not work.
- Test: record a voice note with each answer. "Always" is remembered after a restart, the others are asked again.
- Sources: R:agents-10, P153, P216, T:phantomchat/desktop-permissions

### DSK-011 You can take a permission back
A page lists what the app may be asked for, with a switch. Off means refused, on means asked again. Opening the page changes nothing.
- Bug: opening the page froze the app and allowed everything.
- Test: open the page and close it: nothing has changed. Switch the camera off and use it: refused. Switch it on: the question comes.
- Sources: P216, P220, I219, T:phantomchat/desktop-permissions

## Updates

### DSK-020 It looks for updates by itself
It looks once a day, also when the computer slept in between, and when you press "check now". You see when it last looked, and what it is doing or what went wrong.
- Bug: a laptop that was closed at the wrong moment never looked.
- Test: let the computer sleep for a day. It looks soon after waking. Cut the network: there is a clear message, not "up to date".
- Sources: P165, I164, T:phantomchat/desktop-updates

### DSK-021 You choose when to install
When an update is ready there is one message with "update now" and "remind me later". Later means a day of quiet. It asks once for each version.
- Bug: none known.
- Test: choose later: nothing for a day, then once more. Close the message with Escape: nothing is installed.
- Sources: P459, T:phantomchat/desktop-updates

### DSK-022 "Update now" does everything
The app closes, installs and opens again in the new version, on Windows, macOS and Linux, without you doing anything in between.
- Bug: on a Mac the app hid in the tray and never installed. On Linux it could no longer start after an update.
- Test: update from the previous version on each system, with closing to the tray on. The new version opens and you are signed in.
- Sources: P497, P248, P202, P241, I240, I169, R:agents-14

### DSK-023 It never goes back to an older version
Going from Preview to Stable keeps the version you have until Stable is newer.
- Bug: the app installed an older version, which could not work with the newer data.
- Test: go from Preview to Stable: nothing is installed until Stable has passed it.
- Sources: P175, R:agents-10

### DSK-024 Only a real update is installed
A download that is damaged or not signed by us is refused with a message, and the app goes on working.
- Bug: none known.
- Test: offer a changed file. It is not installed.
- Sources: P560

## Phantoms on this computer

### DSK-030 A phantom that is already here is offered once
If phantombot is already on this computer, the app offers its phantoms one by one. Yes adds it as a contact and changes nothing else. "Not now" is remembered. One you deleted is never offered again.
- Bug: none known.
- Test: start on a computer with two phantoms. Say yes to one and no to the other, and restart: no more questions.
- Sources: CODE

### DSK-031 A phantom in the desktop app may use this computer
A phantom you add in the desktop app gets its tools for this computer at once, without a question. In the browser there is no such thing. If a phantom does not have it, its page shows "Local access not allowed" with a button to allow it.
- Bug: a switch and questions about this only confused people.
- Test: add a phantom on the desktop and let it list a folder. Open an older contact without access: the button is there, and one press is enough.
- Sources: P518, P519, D:LOCAL-TOOLS, T:phantomchat/local-access-chip, I276

### DSK-032 Only that phantom, for you
A request to use the computer counts only when it really comes from a contact with access, in your own chat with it or in a session with it. Requests from any other group and from strangers get no answer at all.
- Bug: a request that did not say from which group it came was not checked.
- Test: send requests as a stranger, as a contact without access, from another group, and without naming the group from a group. Nothing runs and nothing is answered.
- Old app: a request that names no group is still accepted. The phantom must name it, and the app must refuse if it does not.
- Sources: D:LOCAL-TOOLS, I496, T:phantomchat/local-tools-receive, P495

### DSK-033 Those requests are not messages
They never appear in a chat, in the list, as a notification or as unread.
- Bug: none known.
- Test: let a phantom use the computer ten times. The chat shows only its answer and its steps.
- Sources: T:phantomchat/local-tools-receive, D:LOCAL-TOOLS

### DSK-034 Gone is really stopped
If you delete the contact, take the access away, sign out or close the app, running work on the computer stops at once and the access is gone.
- Bug: running work went on, and a deleted contact kept its access.
- Test: start something long and do each of these. It stops within seconds. Add the contact again: it starts with new access.
- Sources: I406, I407, D:LOCAL-TOOLS

### DSK-035 One request runs once
A request that arrives twice or too late does not run again. A phantom can stop its own request. Long output is cut off, and the phantom is told so.
- Bug: none known.
- Test: send the same request twice, and one that has run out. It ran once.
- Sources: D:LOCAL-TOOLS

### DSK-036 You can see what happened
There is a log with time, contact, tool and result, without commands or contents of files.
- Bug: none known.
- Test: let a phantom use three tools and look in the log.
- Sources: D:LOCAL-TOOLS

### DSK-037 A forgotten job does not block the next
A phantom on this computer that waits for an answer, or was stopped halfway, does not count as busy. A new message is always handled.
- Bug: "several chats are working right now" came back although nothing was running, and only retrying helped.
- Test: leave a question for permission open in three chats and stop one halfway. Write in a fourth: it answers.
- Sources: I499

## Models for the whole app

### DSK-040 One place for the models that phantoms use
Decision, voice and search in memory each have a switch, a provider, a key and a model. They count for all phantoms of this app, also those you add later. Parts that this computer cannot do are not shown.
- Bug: none known.
- Test: set all three, add a new phantom, and see that it uses them.
- Sources: P455, P456, P457, P466, I449, I454, I463, T:phantomchat/decision-model-settings, T:phantomchat/voice-models-settings, T:phantomchat/embeddings-settings

### DSK-041 A key is tested and never shown again
You type a key once. The app tests it and says active or refused. After that you see only that there is one, and an empty field keeps it. If the computer cannot store keys safely, the app says so and does not store it.
- Bug: none known.
- Test: enter a right and a wrong key. Reopen the page: the key cannot be read. Save without typing: it still works.
- Sources: P455, P466, T:phantomchat/decision-model-settings, T:phantomchat/embeddings-settings

### DSK-042 The last choice counts
If you change provider while the app is still testing the first one, only the last answer is shown.
- Bug: a late answer put the wrong models in the list.
- Test: choose a slow provider and then a fast one. The list belongs to the last.
- Sources: T:phantomchat/decision-model-settings, T:phantomchat/voice-models-settings, T:phantomchat/embeddings-settings

### DSK-043 Saving says for whom it did not work
If one phantom does not take the change, the app names it. The others do have it.
- Bug: none known.
- Test: stop one phantom and save. Its name is in the message.
- Sources: P455, T:phantomchat/decision-model-settings

### DSK-044 A choice that costs time asks first
Another model for searching in memory means that everything is read again. The app says so and waits for a yes.
- Bug: none known.
- Test: change that model and cancel: nothing changed. Save without a change: no question.
- Sources: T:phantomchat/embeddings-settings, T:phantomchat/phantom-settings-editor

### DSK-045 A phantom can have its own models
On its page you choose the first model and those that take over if it fails, whether it listens and speaks, its voice, and its own choices for decision and memory. It starts with what the app uses. Only what you change is sent, and if saving fails your choices stay on the screen.
- Bug: none known.
- Test: change only the voice: the rest is as before. Remove the middle one of three models: the third moves up. Let saving fail: the screen stays filled in.
- Sources: T:phantomchat/phantom-settings-editor, T:phantomchat/voice-models-settings, P466, P456

### DSK-046 Voice for a phantom elsewhere
A phantom on another computer can get its voice models from here, encrypted and for that phantom only. If it is off or too old, the app says so soon.
- Bug: none known.
- Test: do it with a phantom that is on, off and old. The last two give a message, and nothing waits without end.
- Sources: P456, T:phantomchat/voice-models-remote

## Questions for the principal

None. That phantoms get access to the computer without a question was decided on 30 November.
