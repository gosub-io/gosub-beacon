# BeaconMac

An AppKit browser over Beacon's C ABI. It has no browser logic of its own: it draws a
window, forwards gestures, and asks `beacon-core` for everything it displays. The page is
rendered by Rust on the GPU straight into an `NSView`, with no copy.

## Build and run

From the repository root, build the Rust side first:

```bash
cargo build -p beacon-ffi
```

Only that crate. A bare `cargo build` (or `make build`) builds the Linux frontend,
`beacon-gtk`, which needs GTK4 and rasterizes through Skia. Skia will not compile here: the
engine asks `skia-safe` for the `wayland` feature on every platform, `wayland` implies `egl`,
and `egl` needs `EGL/egl.h`, which macOS does not have. So `beacon-gtk` leaves GTK and Skia
out of a macOS build and stops with directions back here instead: `make build` at once,
`cargo build` once the engine has compiled, which the `beacon-ffi` build then reuses.
`beacon-ffi` renders through Vello and pulls none of it, so it needs neither Homebrew nor
ninja.

Then from this directory:

```bash
swift run BeaconMac https://example.com
```

`Package.swift` links `../target/debug/libbeacon.dylib` (or `../target/release/` for
`swift run -c release`, after `cargo build -p beacon-ffi --release`) and records an rpath,
so the binary finds it without `DYLD_LIBRARY_PATH`. `Sources/CBeacon/module.modulemap` points at
`crates/beacon-ffi/include/beacon.h`, so Swift and C read the same declaration of the
boundary.

## Packaging

```bash
./package.sh          # release build -> build/Gosub Beacon.app and build/GosubBeacon-<version>-<build>-<commit>-engine-<engine commit>.dmg
./package.sh --app    # stop after the .app
./package.sh --native # this Mac's architecture only; combines with --app
```

The app is universal: it runs natively on Apple Silicon and on Intel Macs. Once per machine,
the Intel Rust target has to be installed for the release toolchain in
`scripts/release-toolchain`:
`rustup toolchain install "$(cat ../scripts/release-toolchain)" --target x86_64-apple-darwin`.
The script says so if it is missing. Both sides are built once per architecture and joined with
`lipo`, because SwiftPM needs Xcode to build several architectures in one go and the Command
Line Tools are enough this way. `--native` skips the second architecture, which halves the
build for local testing. The Intel slice runs on an Apple Silicon Mac under Rosetta
(`softwareupdate --install-rosetta`), started with `open --arch x86_64 "build/Gosub Beacon.app"`.

`swift run` gives you a bare executable that finds `libbeacon.dylib` through an rpath into
this working copy, so it runs on the machine that built it and nowhere else. `package.sh`
produces something you can hand to someone: the dylib travels inside `Contents/Frameworks`,
the binary is repointed at `@executable_path/../Frameworks`, the build-tree rpaths are
deleted, and the bundle is signed ad hoc. The script then checks every slice of the
executable for anything still pointing into `target/`, because such an app starts fine on
the machine that built it and on no other, so no local test would catch it. The signing is not optional. `install_name_tool`
invalidates the signature SwiftPM applied, and macOS kills an arm64 binary with a broken
signature rather than warning about it.

`beaconctl` goes into `Contents/MacOS` beside the executable (skip it with `--no-beaconctl`).
That placement is what keeps the keychain quiet: an item trusts the application that made
it, so Beacon creates its profile-key item trusting the `beaconctl` beside it and vice versa.
A `beaconctl` built with cargo elsewhere gets the "wants to use your confidential
information" dialog once per build; "Always Allow" answers it. Over ssh there is no screen
for that dialog, so `beaconctl` refuses with a message instead of waiting on it.

Two things inside the bundle are easy to get wrong. The SwiftPM resource bundle
(`BeaconMac_BeaconMac.bundle`) has to be copied into `Contents/Resources`; without it
`Bundle.module` traps and the About window takes the app down. And `Info.plist` is what
gives the menu bar its name and the About window its version. Without a bundle, both fall
back to the process name and a hard-coded string.

The version (`0.1.0`, from the workspace `Cargo.toml`) changes once a release, so on its own
it cannot tell two builds apart. Each build therefore also records where it came from: the
commit count on `HEAD` goes into `CFBundleVersion` and the short SHA into a `BeaconBuildCommit`
key, with `-dirty` appended when the working copy had uncommitted changes. Both are in the
DMG's file name, in Finder's Get Info (`0.1.0 (1234)`), and in the About window's version
line, whose tooltip adds the build date. The engine is a path dependency, so its commit is
recorded too (`BeaconEngineCommit`, and `-engine-<commit>` in the file name): the same Beacon
commit built against two engine checkouts is two different builds. Built outside a git
checkout, they are `0` and `unknown`.

The icon is the Beacon lighthouse, `crates/beacon-core/resources/lighthouse.svg`. The script
renders it at every size an `.icns` takes (16 through 512, each at 1x and 2x) with the
workspace's `beacon-icon` tool and packs them with `iconutil`.

The disk image opens on `packaging/dmg-background.png`, with the app and the Applications
symlink either side of centre, clear of the submarine below and the wordmark above.

That layout lives in a `.DS_Store` inside the image, and Finder is the only thing that
writes one macOS still believes. Tools that compose the file themselves, dmgbuild among
them, produce records that were correct for years and are now ignored: the icons land where
you asked and the background never appears. Comparing a working image (Firefox's) against a
composed one shows the difference. Finder writes a 950 byte alias, a 1500 byte bookmark in a
format `mac_alias` cannot parse, and a `pBB0` record. The composed file has 364 and 656
bytes, and no `pBB0` at all.

So the script drives Finder over AppleScript, as every shipping app's toolchain does. It
builds read-write, mounts, has Finder set the view, bounds, icon size, background and both
icon positions, detaches (retrying, because Finder holds the volume for a moment), then
converts to compressed UDZO. This needs Automation permission for Finder, which macOS asks
for once. Where that cannot be granted or prompted, such as CI, the script skips the
styling, says so, and builds a plain image.

The background is supplied at 1536x1024 and the window is 768x512 points. The script derives
the 1x representation with `sips` and folds both into one file with `tiffutil`, so the
artwork stays sharp on a Retina display instead of being upscaled.

### Signing

With nothing configured the app is signed ad hoc, which is a demo build: macOS quarantines
anything downloaded, so the first launch has to be right-click -> Open, or
`xattr -dr com.apple.quarantine "Gosub Beacon.app"`. Double-clicking gives "cannot be opened
because the developer cannot be verified", which looks like a broken download but is not one.

`packaging/setup-signing.sh <DeveloperID.p12>` sets up the real thing, once per machine. It
imports the certificate into a keychain of its own -- not the login keychain, which is locked
in an ssh session and makes `codesign` wait forever on a dialog nobody can see -- and writes
`packaging/signing.env`, which `package.sh` reads and git ignores.

Fill in the three `BEACON_NOTARY_*` values in that file with an App Store Connect API key and
`./package.sh` signs with the hardened runtime, notarizes the app, staples it, builds the
image, signs that, notarizes it too and staples it. The app is stapled separately from the
image on purpose: a copy dragged out to /Applications carries its own ticket that way, rather
than asking Apple over the network the first time it opens.

Signing without notarizing is not a halfway house. Gatekeeper refuses it exactly as it
refuses an unsigned app, so the script says so and carries on rather than implying otherwise.

The certificate has to be a **Developer ID Application** one. An Apple Development or Mac
Development certificate imports without complaint and then reports zero valid identities,
which reads like a keychain problem and is not one.

## What it does

Tabs with favicons, close buttons, pinning, drag-to-reorder, an overflow scroller and a `+`
that never scrolls away. Back, forward, reload and stop. An address bar that takes what a
person would type, completes from history, selects on click and restores on Escape.
Bookmarks with a favourites bar, downloads through an `NSSavePanel`, per-tab zoom, keyboard
input to pages, two-finger swipe navigation, pinch to zoom, page and tab context menus, a
hovered-link overlay, multiple windows, private windows, an Engine Room (the developer panel), a Settings
window, session restore, view source, and the About window with the shell's artwork.

Right-click on the page asks the engine what is under the pointer, so the menu offers the
link, image or text that is actually there rather than whatever the pointer last hovered.
⌘-click and middle-click open a link in a background tab, ⇧⌘-click in front of you. Press
and hold Forward to pick a branch when the history has forked.

### Engine Room

The developer panel, shown as "Engine Room" in the menus. `⌥⌘I`, or the Engine Room menu. It docks under the page with three tabs, and its top edge is a
grab strip: drag it to make the panel taller or shorter.

**Log** (`⌥⌘L`). The browser's own records, from the engine's `log` crate: time, level,
source crate and message, filterable. It follows new records while you are scrolled to the
bottom, and stays put otherwise. What is captured depends on `BEACON_LOG` and `RUST_LOG`,
which default to warnings only, so an empty log usually means the level rather than a broken
panel. Try `BEACON_LOG=info swift run BeaconMac`.

**Network** (`⌥⌘N`). Every request this tab made, with status, method, kind, size, elapsed
time, and a waterfall bar split into waiting for the server and receiving the body. A
request still in flight shows which phase it is stuck in and for how long, which is more use
than the word "loading". Selecting one fills the pane beside it, in five tabs: an overview,
the request line and its headers, the response and its headers, the captured body, and where
that request's time went (DNS, connect, waiting, receiving).

**Timings** (`⌥⌘T`). The engine's timing table, slowest namespace first, with count, total,
average, p50, p95 and max. Every column sorts; each namespace explains itself on hover, from
the engine's own table. Reset starts again from nothing, which is how you time one navigation
rather than every navigation since launch. The Log and Network tabs deliberately do not sort:
their order is when things happened, which is itself information.

The panel polls four times a second while open, and not at all while closed. All three tabs
read snapshots rather than live tables: log records arrive on whatever thread the engine is
on, requests are folded together as their events go past, and the timing table is written
continuously.

Opening the panel also turns on body capture and unredacted headers, and closing it turns
them off. A page nobody is inspecting should not pay to have its responses copied into
memory, and a panel nobody has open has no business holding your `Cookie` header. The cost
is that a request which finished before you opened the panel has no body to show, and says
so.

The buffer, the request log and the timing wrapper live in `beacon_core::devtools`, not
here. The GTK shell has the same pane over the same data; this file only draws it.

### Advanced Settings

`⌘,`. The engine's own settings store, one row per key, with the editor its type asks for: a
switch for a boolean, a popup for a setting restricted to named values, a number field for a
bounded number, text for the rest. A changed key is shown in bold and can be put back with
the arrow beside it, which forgets the override rather than storing a copy of the default.
Some settings (`net.*`) are read once when the engine starts, so a change may only take
effect next launch; the window says so. The GTK shell shows the same store as its
`gosub://config` page.

The `dns.*` settings the chosen DNS mode does not use are greyed out, with the reason. What is
wrong with a value is shown while it is typed, and at the top when it is refused. With DoH or
DoT chosen, `dns.mode` offers DNS providers; picking one fills in its server and addresses. The
rules and the list of providers come over the ABI.

### The DNS question

With `dns.remote.fallback` set to `ask`, a strip above the page asks whether the system's DNS
may look names up while the DoH or DoT server cannot be used (`DnsQuestionStrip.swift`). Normal
windows share one browser, so each of them shows it and one answer counts for all; private
windows have a question of their own. The texts come over the ABI.

### Pickers

The engine draws no pickers of its own. An `<input>` of type `color`, `date`, `time`,
`datetime-local`, `month` or `week` that is clicked (or gets Enter/Space) arrives as a
`BEACON_PICKER` event with the kind, the control's current value and its `min`/`max`/`step`,
and this shell opens one of two pickers (`ColorPicker/`) as a sheet of the browser window --
modal to it, so the page cannot be used or closed until the picker is answered -- both
transcribed from the Figma files rather than laid out by eye. Every change goes straight back through
`beacon_picker_set`, so the control on the page follows the picker; Cancel sends the
original value before `beacon_picker_close`.

**Colour** (`ColorPickerWindow.swift`, from `Picker – Full Design.svg`, 1396 × 910 pt): not
`NSColorPanel`, which speaks in colour spaces and its own swatch drawer, but a picker built
around what a web form holds -- six hex digits in sRGB, and 148 names. A saturation/value
plane with hue and opacity strips, a hex field, a CSS-name field that takes anything a
stylesheet would (`rebeccapurple`, `rgb(102 51 153)`, `hsl(270 50% 40%)`), RGB and HSL
fields, up to ten quick swatches (right-click to remove; the "+" goes when the row is full), an eyedropper that samples any pixel on screen
(macOS's own `NSColorSampler`, so no permission prompt), and the named colours as a
searchable list beside it. Whatever the plane lands on, the nearest name is shown; an exact hit says so and
lists its aliases (`gray`/`grey`, `aqua`/`cyan`). Searching for a name that is itself a
colour (`purple`) also turns up the names nearest to it. The parts are the Full Design's, laid out in the shared
picker shell at 960 × 600 rather than the design's 1396 × 910, which covered most of a
laptop screen. The form control is opaque, so
its opacity strip changes only what the hex field shows: the page gets the opaque part. The design's "Page" chip (colours the page uses) is
not offered: it needs an engine API that does not exist yet; its "Show all 148 CSS colors"
button is not either, since the list already shows them all when nothing is searched. How much of the picker
appears is the engine setting `useragent.colorpicker.details` (in Settings, under
useragent): `full`, `nocss` (no list card, 690 × 600), or `packed` (the plane and the hue
strip with a hex readout, 362 × 312, no sidebar or fields).

**Date and time** (`PickerWindow.swift`, from the three time-picker screens `Picker – Time
Select 12h.png`, `... 24h.png` and `Picker - Quick Select.png`, 983 × 910 pt, drawn at 0.7 of that unless
`BeaconPickerScale` in the defaults says otherwise): the large shell, whose sidebar offers the input's own section -- Time, Date, Month or Week, or Date
and Time for `datetime-local` -- and Quick select. Time is the clock face with the hour
numerals on the outer ring and the minutes on the inner one, as designed, and the hands
the conventional way round: a short hour hand and a long minute hand, each ending in a
numbered knob that drags (the hour hand sits on whole hours, and in 24 h mode the ring shows 00-11 or
12-23 for the chosen half); a PM/AM column (00-11 / 12-23 in 24 h mode); Hour and Minute steppers (a
`step` under a minute adds Seconds); and a caption naming the time and its daypart. A
12 h / 24 h toggle in the card's corner is remembered across pickers and otherwise follows
the locale. Quick select lists relative rows (Now, In 15 minutes, …, drawn as filling
pies) and dayparts (Morning 06:00, Noon, Evening 18:00, Night 00:00), or for the date
kinds relative days and jumps (Next Monday, Next month, …). Date (from the eight `Date Picker – …` screens) is the
calendar: Today at the top right, a month title that drills down into a month & year view
(a grid of months, a year stepper, a grid of years), a grid with the neighbouring months'
days greyed and the chosen day as a disc, Day/Month/Year steppers that take typing (a month
by name or number) and the up/down arrow keys, and the chosen date spelled out with its
weekday. Days outside `min`/`max` or off the `step` grid are greyed; a `week` input tints
the chosen week's row; a `month` input opens on the month & year view, with the chosen month
spelled out at its foot and quick picks of This month, Next month, In 3 and 6 months,
January next year, Same month next year. Quick select for
the date kinds lists Today, Tomorrow, This weekend; Next Monday, Next Friday; In 1 week,
In 2 weeks, In 1 month. A `datetime-local` input has Date and Time sections, captions
naming the whole value ("Tuesday, 15 September 2026 at 10:30 PM"), and a Quick select
page with a Day group and a Time group so both halves can be picked there; its Now sets
both. OK commits, Escape cancels.

The sidebar artwork is `Resources/picker-sidebar.png`, cut from the design file; the
submarine is drawn as the design draws it (hull, tower, periscope, three portholes).

### Session restore

Beacon writes the open tabs as it runs, so launching with no address on the command line
brings back the last session: pinned tabs still pinned, the same tab in front. Give it a URL
and that is what you get instead. Private windows neither restore nor contribute.

### Private windows

`⇧⌘N` runs a second engine. Privacy is a property of the engine's zone (memory-only cookies
and storage, no visits recorded) and there is no way to make one tab of a session private.
All private windows share one such session, and it is destroyed when the last of them
closes. Everything it held was in memory, so that is what forgets it. Bookmarks and settings
stay shared and persistent, as they do in Safari and Chrome. The window carries dark chrome,
a `Private` label in the tab strip and a title suffix, so it can be told apart without
relying on colour.

The About artwork lives in `Sources/BeaconMac/Resources/` as a copy of the GTK shell's
`crates/beacon-gtk/resources/`, because SwiftPM will not take resources from outside its own
target directory. Change the art and both need updating.

`about.png` is the day scene and `about-credits.png` the night one, behind the credits list.
Neither carries text the window needs to own: the version, copyright and gosub.io link sit in
the action bar, where the version comes from the build and the URL is a real link. The
artwork runs edge to edge behind them.

The credits are white text with a shadow, over the night scene, inset to 56% of the artwork's
width so they fall on open water -- clear of the lighthouse, the moon and the gradient into
the branding -- with the scroller on the right edge.

## Where it deliberately differs from the GTK shell

The GTK frontend is the reference for what the browser does. How it is offered follows
macOS, not GNOME:

| GTK | here | why |
|---|---|---|
| Headerbar with a hamburger | a real `NSMenu` bar | not optional on macOS; an app without one reads as broken |
| `Ctrl` shortcuts | `⌘` shortcuts | `Ctrl+W` on a Mac does nothing a user expects |
| `Alt+←` / `Alt+→` for history | `⌘[` / `⌘]` | Alt+arrow is a word-jump in every Mac text field |
| `F11` full screen | `⌃⌘F`, native full screen | F11 is Mission Control's |
| `Ctrl+Shift+D` dark-mode toggle | follows the system | appearance is a System Settings choice on macOS; apps do not each ship a toggle |
| `Ctrl+Shift+P` private window | `⇧⌘N` | what Safari and Chrome both bind; `⌘P` is Print and must stay that way |
| Permanent status bar | a floating overlay over the page | Safari's placement; a strip of window is a waste on a laptop |
| `F1` opens About | the application menu | where every Mac user looks first; F1 is a brightness key |
| `Ctrl+A` in the address bar moves to line start | selects all | the emacs binding is macOS's, but a browser address bar is not a text editor, and this is what the gesture means everywhere else |
| Log pane | `NSLog` to the console | `Console.app` is where a Mac developer already looks |
| `gosub://config` settings page | a Settings window at `⌘,` | where every Mac app keeps them, and a browser page that is really a preferences panel invites suspicion |
| `F2` shortcuts window | the menu bar | every shortcut is already written beside the command it runs |
| Crashed tab renders a page | an overlay over the page area | there is no engine worker left to render one with |
| (nothing) | two-finger swipe to navigate, pinch to zoom | expected on a trackpad, and absent from the GTK shell |

`beacon-core` owns the rules, so behaviour that is the browser rather than the chrome (the
last tab refusing to close, pinned tabs holding the left of the strip, what counts as a URL)
is identical on both.

## What it does not do

- No find-in-page. The engine has no search API, so this is not a shell gap.
- No Mute Tab. The GTK tab menu has the item, but it is a `@todo` that logs "Tab should be
  muted"; the engine plays no audio yet.
- No page console. The engine runs no scripts, so there is nothing for a page's own
  `console.log` to have written. The Log tab shows the engine's log instead.
- No back-history menu. `beacon-core` exposes the forward branches of its history tree but
  not a flat back list, so press-and-hold works on Forward and has nothing to show on Back.
  Address-bar completion is a separate thing and does work: it searches the visited pages
  store, which the engine fills on every `http` and `https` navigation.
- No downloads window, only the toolbar button's list: filename, progress, and click to
  open. The GTK shell's popover shows the same three things.
- Marked text is accepted and dropped. A CJK composition commits correctly through
  `insertText`, but there is no inline candidate display, because the engine has no API for
  one.

## If something looks wrong

- Nothing in the page area. The view attaches once the window exists and has a non-zero
  size. If `beacon_attach_view` failed there is a `could not attach a view` line in the log;
  run with `BEACON_LOG=info` for the reason.
- Blurry text on a Retina display. The scale is sent with the viewport, and the log line
  reports it. `@1.0x` on a Retina panel means `backingScaleFactor` was read before the
  window had a screen.
- Clicks landing in the wrong place. `PageView.isFlipped` returns true so AppKit's
  coordinates match the engine's top-left origin, and page coordinates are divided by the
  zoom. Remove either and clicks drift.
- Typing does nothing. The page view has to be first responder, so click the page once.
  Anything with ⌘ held is left to the menu bar on purpose.
