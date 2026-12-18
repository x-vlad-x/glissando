# Changelog

## 1.0.0-rc.6 – sixth release candidate

A held Backspace repeats in Telegram Desktop, reported from an FLX1s+, and no
longer deletes text behind the emoji search or in the next field.

- Holding Backspace repeats in Telegram Desktop, sliding on the space bar
  moves the cursor further than one character, and the symbols stay open
  after Backspace. Telegram asks for the keyboard again after each of these
  keys, and the keyboard took that for a new text field. Thanks to schematic
  for the report (#60)
- A held Backspace vibrates once, when it is pressed, instead of at every
  repeated deletion
- Holding Backspace goes on to whole words, and sliding left from it deletes
  the words it counts, in fields that never tell the keyboard their text, such
  as those in Telegram Desktop. Both deleted single letters there, and still do
  in password, PIN and other sensitive fields, where a word could be the whole
  password. The slide shows how many words it deletes there, beyond the word
  being typed, since the rest of the text is not known
- Sliding left from Backspace in a password, PIN or other sensitive field no
  longer shows the text to be deleted in the suggestion strip, only the count.
  The slide and a held Backspace delete single letters there, also when the app
  tells the keyboard the text; they used to delete whole words then, possibly
  the whole password. A held Backspace no longer slows down there
- Space after sliding left from Backspace to delete words types a space. Right
  after `hello world `, deleting `world` and pressing Space gave `hello. `
- A field an app marks as hidden or sensitive stays private when the app also
  sets a hint the keyboard does not know. The keyboard then ignored all hints
  of the field, so suggestions, learning and glide typing were on, unless it
  was a password or PIN field. No app is known to do this
- Holding Backspace or sliding left from it during an emoji search edits the
  search. Both used to delete text in the app's field behind it
- The text shown while sliding left from Backspace disappears when the slide is
  cut short, for example because the field turned into a password field. It
  used to stay in the suggestion strip until the next key press
- Sliding left from Backspace with text selected no longer shows the words
  before the cursor. Only the selection is deleted then
- A letter picked from a long-press popup during an emoji search goes into the
  search. It used to be typed into the app's field behind it
- Tapping another key, picking a letter from a long-press popup or sliding on
  the space bar ends a Backspace that is repeating. Holding Backspace and
  pressing Enter with a second finger could go on deleting in the next field,
  where GTK had selected all the text, so that text was lost
- Space after moving the cursor by sliding on the space bar types a space. In
  fields that never tell the keyboard their text, sliding back over the space
  in `hello world ` and pressing Space replaced the `d` with a full stop. In
  other fields this happened after sliding to the end of an earlier line, and
  Backspace there could delete too much. Arrow keys and Ctrl shortcuts, which a
  local layout can add, had the same fault
- Backspace after replacing selected text with an emoji or by voice deletes one
  letter. The keyboard still counted the replaced text, so it could delete what
  came before it
- Space after pasting from the clipboard panel types a space in fields that
  never tell the keyboard their text. Pasting `foo` after `hello ` and pressing
  Space gave `hello fo. `. A letter typed after pasting into such a field while
  it was empty is no longer a capital
- Pasted words are no longer learned. The word typed after a paste was stored
  together with the pasted one as a word pair, and a pasted word changed with
  Backspace was stored as a new word. Pairs now start only with a word that was
  typed, glided or dictated since the keyboard started, which also covers text
  pasted from an app's own menu. A word reopened with Backspace from text that
  was already in the field is not stored either
- With personalization off, no word is stored any more. Undoing an
  autocorrection with Backspace, or picking the word as typed from the
  suggestions, still saved that word to the learned words

## 1.0.0-rc.5 – fifth release candidate

The keyboard no longer covers the text field in Telephony, reported from an
FLX1s+.

- Apps shrink above the keyboard every time it opens. After the keyboard
  was hidden and shown again, GTK 4 apps such as Telephony sometimes kept
  their full height, so the text field stayed under the keyboard until
  something else redrew the screen. On the FLX1s this happened in 20 of 35
  shows, and in none of 50 with the fix. Thanks to schematic for the report
  from an FLX1s+
- The keyboard no longer redraws continuously after running for 49.7 days.
  Its millisecond clock wraps then, and a glide trail could keep the
  keyboard animating, using battery, until the clock wrapped again
- When the screen the keyboard is shown on goes away, a key held at that
  moment is released, so it cannot keep repeating, and Phosh is told the
  keyboard is hidden, so the home bar's long press shows it again
- If the keyboard cannot draw a frame, it keeps the last one on screen and
  logs why, instead of disappearing without a message

## 1.0.0-rc.4 – fourth release candidate

Voice typing with quiet microphones, reported from an FLX1.

- Voice typing works with quiet microphones. On an FLX1 speech at arm's
  length reaches about -55 dBFS, 25 dB below the FLX1s and far below the
  fixed level speech had to reach, so the keyboard showed "Speak now…" and
  then closed without text. Speech is now judged against the background
  noise of each recording. Thanks to schematic for the report and the
  measurements from an FLX1
- When the microphone delivers no sound at all, voice typing says "The
  microphone gives no sound" instead of "Speak now…" followed by nothing
- Tapping the microphone again during recording always transcribes what was
  recorded, even when nothing counted as speech
- The voice level meter uses a decibel scale, so a quiet voice moves it
  visibly; it used to show one bar for silence and for quiet speech alike
- When voice typing ends without text, the suggestion strip says
  "No speech heard" instead of closing silently
- A voice recorder that starts but delivers no sound is skipped for the next
  one. On FuriOS `pw-record` exits after 24 bytes; without `parecord` voice
  typing would have recorded nothing

## 1.0.0-rc.3 – third release candidate

Fixes found with 1.0.0-rc.2, among them typing in Flutter apps, and the
results of the device checks on the FLX1s with phoc 0.58 and GTK 4.24.

- Typing works in Flutter apps such as FluffyChat and Flexify. Flutter
  includes the word being typed in the text it reports back to the keyboard,
  which the keyboard took as the word already finished: every letter after
  the first then replaced the one before. The keyboard now replaces the
  reported word itself, which also covers phoc and Qt finishing the word on
  a touch. Thanks to [@nico359](https://github.com/nico359) for the report
  (#47)
- Glide delete over several words in Flutter apps removes the words behind
  the word being typed too, not only that word
- Voice typing no longer forces a language the typing has not clearly shown:
  with English and German enabled, English speech was recognised as German.
  The speech engine now detects the language itself until one is clearly
  ahead, and a Russian layout still selects Russian
- Text inserted after Enter (voice typing, emoji, clipboard) no longer starts
  with a space in apps that do not mark their text view as multiline, such
  as GNOME Text Editor
- German texts in the settings app and the quick menu are reviewed: glide
  typing is now "Wischeingabe", and several labels read more naturally (#25)
- postmarketOS is listed as not supported in 1.0: there is no APK package,
  and the keyboard is started by a systemd user unit (#19)
- Release files carry a signed build attestation that
  `gh attestation verify` checks (#16)
- The README describes the versioning and support policy from 1.0.0 on (#32)

## 1.0.0-rc.2 – second release candidate

Bug fixes for text editing found while testing 1.0.0-rc.1 on the FLX1s.

- Backspace and the backspace glide no longer garble text after you move the
  cursor or select text by touching the field. GTK does not tell the
  keyboard about these, so the keyboard deleted letters at the old cursor
  position ("Hello world foo" became "Hello wfo|d foo") or deleted only part
  of a selection. Until the app reports the text again, deletions now go out
  as key presses, which the app applies at its real cursor
- A word reopened with backspace is no longer auto-corrected when you finish
  it without typing new letters
- Touching the field in the middle of a sentence no longer turns on shift

## 1.0.0-rc.1 – first release candidate

From this candidate on, only bug fixes go into 1.0.0. The scope and the
compatibility promise are in [docs/RELEASE-1.0.md](docs/RELEASE-1.0.md).

- Packages are available from the signed APT repository at
  <https://deb.xvlad.com>, so updates arrive with `apt upgrade` (#21)
- The Debian version now carries a revision: this candidate is
  `1.0.0~rc1-1`, and 1.0.0 will be `1.0.0-1`, which sorts as newer
- The keyboard registers with gnome-session, which Phosh requires of a
  required session component. Without it, sessions started from
  `sm.puri.OSK0.desktop` failed with "Oh no! Something has gone wrong".
  Thanks to [@VipinVIP](https://github.com/VipinVIP) for tracking this down
  on a system without systemd and proposing the fix (#1)
- A recording no longer stays in the runtime directory when a field loses
  focus during transcription: the audio file now has no name (#23)
- `GLISSANDO_DEBUG` no longer logs the letter of Ctrl and Alt shortcuts,
  `GLISSANDO_DEBUG_INPUT` logs nothing in password fields, and crash messages
  no longer quote text (#23)
- With the automatic theme, a change of the system colour scheme applies at
  once (#5)
- Turning the screen keyboard off or on in the system settings applies at
  once instead of at the next login (#4)
- The settings app no longer overwrites changes made from the keyboard's
  quick menu while it is open (#3)
- Recent emoji and pinned clipboard items are written atomically and readable
  only by you, so a crash during a write can no longer lose them (#6)
- Glide typing is off in password and other sensitive fields, where its
  candidates showed the typed word in the suggestion strip
- "Delete learned words" in the quick menu also deletes the words of languages
  that are not enabled
- A damaged `config.toml` no longer deletes learned words and is no longer
  replaced by the defaults; quick menu changes are saved once it is fixed
- During fast typing the field no longer keeps showing an incomplete word:
  an update that the compositor dropped because it crossed a reply from the
  app is sent again
- After a crash, systemd restarts the keyboard again, and after three
  crashes within five minutes Stevia or Squeekboard takes over. Until now
  the keyboard service stopped after the first crash, leaving no screen
  keyboard (#9)
- `glissando-voice --help` prints usage instead of starting to record, and
  unknown options are rejected (#42)

## 0.3.0 – third preview

- The second letter of a word no longer replaces the first when typing into
  a field whose text is selected (GNOME Maps search after picking a result):
  a text change around the preedit keeps the word being composed
- Words are no longer doubled or split after touching the app while
  composing on Phosh: phoc commits the preedit itself, which is now
  recognised
- A word being composed when the field loses focus is no longer typed into
  whatever has the focus next
- Long press on the Phosh home bar shows and hides the keyboard, as with
  Stevia: visibility changes now reach Phosh (the `PropertiesChanged`
  signal had the wrong signature)

## 0.2.0 – second preview

- Words no longer split in two after moving the cursor in Qt apps and other
  clients that do not report why the text changed: edits are recognised by
  comparing the text, late reports of our own typing are ignored
- Backspace with a selection deletes the selection with a key press
- A field without surrounding text no longer inherits the previous field's
- Terminal keys: Esc, Tab, Ctrl, Alt and arrows above the letters in
  terminals (and when typing without an input-method client); Ctrl and Alt
  apply to the next key, arrows repeat while held
- Apps where the keyboard does not open by itself (Calculator by default),
  with a settings page to pick installed apps and import Stevia's list

## 0.1.0 – first preview

- Wayland keyboard for Phosh: input-method-v2, virtual keyboard fallback,
  `sm.puri.OSK0`, layer-shell, fractional scaling, portrait and landscape
- Layouts: English (QWERTY), German (QWERTZ), Russian (ЙЦУКЕН), symbols,
  number/phone/PIN pads, email and URL variants
- Glide typing with trail; space-bar cursor control; glide delete
- Suggestions, next-word prediction, spatial auto-correction with undo,
  multilingual typing with language detection, on-device learning
- Emoji panel with search and suggestions, clipboard history, quick menu,
  one-handed mode, number row
- Local voice typing (whisper.cpp) as an optional package
- GTK4/libadwaita settings app (EN/DE/RU)
- Debian packages registering a non-default Phosh-OSK alternative
- Privacy: no network code, kernel-enforced network ban, automated checks
