# INSTALL_MACOS.md — PocketTTS-GUI-Rust (macOS, Apple Silicon)

## Installing from the DMG

1. Download **`PocketTTS-GUI-Rust-macOS-arm64.dmg`**.
2. Double-click the DMG — a Finder window opens with the
   **PocketTTS-GUI-Rust** app icon on the left and an **Applications**
   shortcut on the right (an arrow shows the direction).
3. Drag the app icon onto **Applications** (this copies the app; nothing
   else is installed into your system).
4. Eject the mounted volume (`PocketTTS-GUI-Rust`) in Finder's sidebar,
   then double-click **PocketTTS-GUI-Rust** in Applications.

The app is fully self-contained: Shtorm TTS models (Fast/Slow, FP32 +
INT8), ONNX Runtime and FFmpeg are bundled inside — no internet
connection, Homebrew, Python or Rust needed. Requirements: Mac with
Apple Silicon (M1/M2/…), macOS 13 Ventura or newer. You may also run the
app directly from the DMG or from any folder — copying to Applications
is recommended but not required.

**Verifying the download:**

```
shasum -a 256 PocketTTS-GUI-Rust-macOS-arm64.dmg
```

Compare with the SHA-256 checksum published next to the release. You can
also verify the image itself: double-click mounts it read-only; a broken
DMG simply fails to mount.

## Running on macOS (Unsigned App)

PocketTTS-GUI-Rust is distributed **without a paid Apple Developer ID
certificate** and is **not notarized** by Apple. This keeps distribution
free; as a trade-off, macOS Gatekeeper may display an
"unidentified developer" warning when you open the app for the first
time.

**Standard Launch Method:**

1. Copy **PocketTTS-GUI-Rust.app** to your **Applications** folder
   (drag it from the DMG window, see above).
2. **Control-click** the app icon and select **"Open"**.
3. If macOS offers an **"Open"** confirmation dialog, click **Open**.
4. Subsequent launches can normally be performed by double-clicking the app.

On first launch, macOS may also ask for permission to access your
**Documents** folder — this is where synthesized audiobooks are saved by
default (`Documents/PocketTTS-GUI-Rust/Output`). Click **Allow** if you
want the default location, or pick any other output folder inside the app.

**If the "Open" option is unavailable:**

1. Try opening the application normally once (double-click).
2. Open Apple menu → **System Settings → Privacy & Security**.
3. Scroll down to the **Security** section.
4. Click **"Open Anyway"** for PocketTTS-GUI-Rust if that option is shown.
5. Confirm that you want to open the application.

**If macOS says the app is "damaged" and can't be opened:**

Do not assume it is a Gatekeeper issue. First check the integrity of the
download itself:

1. Verify the DMG's SHA-256 checksum (command above) against the
   published value; re-download if it differs.
2. Re-mount the DMG and copy the app to Applications again.
3. If you use Terminal, you can additionally confirm the app signature
   inside the copied app is intact:

   ```
   codesign --verify --strict --verbose=2 /Applications/PocketTTS-GUI-Rust.app
   ```

   ("…valid on disk / satisfies its Designated Requirement" means the
   bundle is intact — the warning is then purely the missing Developer ID
   / notarization, i.e. the Gatekeeper situation described above.)

Only after the image and the app are confirmed intact, and the problem is
confirmed to be Gatekeeper quarantine metadata of a trusted application,
remove that attribute. Open **Terminal** and enter:

```
xattr -dr com.apple.quarantine
```

Include the trailing space, then drag **PocketTTS-GUI-Rust.app** into the
Terminal window and press **Enter**.

As an alternative for a verified, trusted application, the broader command

```
xattr -cr
```

(drag the app after it as well) removes **other extended attributes too**,
not only the quarantine flag — use it as a last resort.

Do **not** use `sudo` for these commands, do not disable Gatekeeper
globally, and do not bypass a warning about genuinely corrupted downloads
or malware.

## Legacy ZIP distribution

Older releases may be distributed as
`PocketTTS-GUI-Rust-macOS-arm64.zip`: extract it with a double-click,
then follow the same steps (drag the app to Applications,
Control-click → Open on first launch).

**Uninstalling:** drag PocketTTS-GUI-Rust.app to the Trash. User settings
are stored separately in
`~/Library/Application Support/PocketTTS-GUI-Rust/` — remove that folder
too if you want a fully clean state (audiobooks in
`~/Documents/PocketTTS-GUI-Rust/` are yours and are never touched by the
app without your explicit action).
