---
name: phone-app
description: Preview an Android change or prepare an exact build for TestFlight or Google Play internal testing.
triggers: [Android preview, TestFlight, Play internal testing]
---

A box with the SDK can build Android. Preview on a Linux host with KVM and
Orca. Distribution needs a store account; testing needs a real phone. Ask the
project agent: “Load phone-app. Show this change, then prepare this exact build
for our TestFlight internal group or Google Play internal test. Stop before upload.”

Never submit without explicit authority. A preview stops at the emulator.
Agree on one action and its expected result. Use sample data.

- At any SDK or store terms, sign-in, second factor or payment, stop for the
  person responsible. Never accept licences automatically. Keep accounts, keys
  and keystores out of project folders and boxes, and private data out of chat.
- For distribution, record the clean revision (`git rev-parse HEAD`), app ID,
  version, build number or versionCode and last working revision. Check the
  project, team, signer, store record and tester list. Stop on any mismatch,
  unknown, concurrent release or reused number. Never auto-submit, select the
  latest build, invite external testers, make a public link or release to production.

## Android preview on Linux

The box's `adb` alone cannot build or start a phone. Use a host with the SDK,
Android emulator and system image, a dedicated virtual phone, a running Orca
server and about 9 GB free. Check `test -w /dev/kvm` first. If it fails, move
the preview to a suitable host (on Fab require `--require probe=kvm-qemu`).
From the Gradle root run `./gradlew assembleDebug` as one build job. Use that
run’s debug APK and package. Set AVD, APK (absolute path) and PACKAGE; replace
the example labels. The server CLI is `orca-ide`, not the Linux screen reader.

Run from the project root. Register it once and note which phones are running:

```sh
orca-ide repo add --path "$PWD"
orca-ide emulator devices --json
orca-ide emulator attach "${AVD:?}" --json
```

If the first attach cannot fetch scrcpy (`emulator_helper_failed`), check
`adb devices`. If the target started, append `--device SERIAL` to each remaining
command, including cleanup, using its exact serial. Use plain English input in
this mode. Stop if the target is ambiguous.

```sh
orca-ide emulator install "${APK:?}" --reinstall --json
orca-ide emulator launch "${PACKAGE:?}" --json
orca-ide emulator wait --label "Welcome" --json
orca-ide emulator tap --label "Name" --json
orca-ide emulator type "Sample" --json
orca-ide emulator wait --label "Sample" --json
orca-ide emulator screenshot --out shot.png --json
```

Open the picture. Check startup, the changed flow and a wrong entry. Once filled,
the field’s label is its text, not its hint. Use `orca-ide emulator ax --json`
to find it. A successful tap followed by the home screen can mean a crash:
`orca-ide emulator exec --command "logcat -b crash -d -t 40" --json`.
If you started the emulator, run `orca-ide emulator shutdown --json`; otherwise
use `orca-ide emulator kill --json` to leave the phone running.

## iPhone → simulator check (no phone, no account)

A Mac with Xcode can install, launch, photograph and log a finished `.app` on
an iOS Simulator with `xcrun simctl` alone — no device, no account, no build.
On a borrowed Mac: work only in a folder of your own, install nothing on the
host, accept no terms or sign-ins, delete the folder after.

1. Check first: `xcrun simctl list devices available` — pick a Shutdown iPhone
   under an iOS runtime. On someone else's Mac prefer
   `xcrun simctl create <name> "iPhone 17" <runtime>` and `simctl delete` it
   after, so no existing device changes. Then `xcrun simctl boot <udid>` and
   `xcrun simctl bootstatus <udid> -b`; first boot runs data migration and the
   wait can take a minute or two. (The loan Air prints "Install Failed:
   Authorization is required to install the packages." on every simctl call —
   host noise, ignore it.)
2. Source a finished simulator `.app` — built for `iphonesimulator` (arm64 on
   Apple Silicon), never an `.ipa`. A simulator app is not boxed in: it runs as
   the Mac's logged-in user and can read what that user can. So take only a
   `.app` the project under test built itself (its CI), never a stranger's
   prebuilt release; a sha256 from the same publisher does not say who built
   it. If none exists that is a finding; do not build one on a loan.
3. `xcrun simctl install <udid> "<dir>/App.app"` then
   `xcrun simctl launch <udid> <bundle-id>`; launch prints the PID. Find IDs
   with `xcrun simctl listapps <udid>` or `xcrun simctl appinfo <udid>
   <bundle-id>`.
4. Look: `xcrun simctl io <udid> screenshot shot.png`, pull it back and open
   it. A successful launch can still be a crash — read the picture; an agent
   that cannot view images says so and stops, it never guesses at a PNG.
   The app's own pictures can come out landscape where system shots stay
   portrait — orientation alone is not a wrong-device sign.
5. `simctl` cannot tap: `ui` sets appearance, contrast and text size only,
   `io` does screenshots and video, and `idb` or XCUITest means installing or
   building. Headless driving that does work: `xcrun simctl openurl <udid>
   <url>` opens the URL in Safari; `xcrun simctl privacy <udid>
   grant|revoke|reset <service> <bundle-id>` answers permission prompts ahead
   of time (`grant all` verified to write the sim's TCC.db; a per-service
   `grant location` wrote no row for the test app — prove grants in
   `data/Library/TCC/TCC.db` if it matters); plus `terminate`, launch args
   and env via `SIMCTL_CHILD_*`, `push` (reaches only an app with its own
   remote-notification registration — otherwise UNErrorDomain 2003),
   `location set`, `status_bar`, `pbcopy`. A real tap needs a person at the
   Simulator window or software you may not install — say so and stop.
6. Log: `xcrun simctl spawn <udid> log show --last 10m --predicate
   'process CONTAINS[c] "<AppName>"' --style compact`, or relaunch with
   `--console` (or `--stdout=<path>`/`--stderr=<path>`) to capture the app's
   own output.
7. Restore: `xcrun simctl uninstall <udid> <bundle-id>` if the sim is not
   yours, `xcrun simctl shutdown <udid>`, `simctl delete <udid>` if you
   created it, delete your folder, confirm with `ls` and `df -h`.

## iPhone → internal TestFlight

1. On an authorized release machine check the EAS project, Apple team, bundle ID
   and `ascAppId`. Check that the submit profile names no groups and automatic
   tester distribution is off. Use an existing store profile, not ad hoc signing.
2. Only with permission to send source to the cloud Mac and an approved build plan,
   run `eas build --platform ios --profile production --non-interactive --wait`.
   Set BUILD_ID to the UUID returned by this run. Stop if setup is incomplete.
3. Run `eas build:view "${BUILD_ID:?}" --json`. Require a finished build matching
   the revision, project, platform, version and build number. With approval for
   this upload, send only it (the production profile builds for the store, not a
   public release):
   `eas submit --platform ios --profile production --id "${BUILD_ID:?}" --non-interactive --wait`.
4. Wait for that version and number in App Store Connect → TestFlight. After
   processing, have a person verify and assign it only to the agreed internal group.

## Android → Play internal testing

1. On the designated signer only, use the project’s configured upload key and
   `./gradlew :app:bundlePlayRelease` for a Play flavor (`:app:bundleRelease`
   for an unflavored app). If unavailable, stop. Never copy or replace the key.
2. Set AAB to this run’s exact bundle path. Run `jarsigner -verify "$AAB"`,
   `keytool -printcert -jarfile "$AAB"` and `sha256sum "$AAB"`. Require a verified
   signature and match SHA-256 to Play’s **upload certificate**, not its app signing
   certificate. Record the file digest separately.
3. Have a person recheck the digest, upload that AAB in Play Console → Internal
   testing, verify package, versionCode and tester list, then start only that
   internal rollout. Do not uninstall a differently signed app; use a spare phone.

## Confirm or roll back

Report revision, build number/code and actual state: built, uploaded, processing,
available, installed, or tested. Only a tester can confirm the exact build on a
real phone, cold launch and the agreed action. Record the result, not their identity.
On failure stop distribution: have the operator expire the TestFlight build or
pause Play testing. This does not undo installs. Rebuild the last working revision
with a higher number and repeat the same checks before offering it internally.
