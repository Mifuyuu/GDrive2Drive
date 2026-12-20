# GDrive2Drive

Mounts your own Google Drive as a Windows drive letter. One small Rust program with a
[CPUI](https://cpui.io) window, on [WinFsp](https://winfsp.dev). The drive stays mounted when the
window is closed.

> **Beta.** The app's own file system replaced rclone on 2026-12-20. It passed its tests, also one run
> with the real Google Drive, but has not been in daily use. Keep another copy of files that matter.
> See [what has been tested](#what-has-been-tested).

```
File Explorer → WinFsp → files, cache and upload queue → Google Drive API
Settings window / tray icon → supervisor thread ↗
```

## Is this allowed by Google?

Checked on 2026-12-20. This is a reading of Google's published rules, not legal advice.

Nothing found in them forbids it: the app uses the official Drive API, with OAuth, for your own
files. What keeps it within the rules:

| Rule | What the app does |
|---|---|
| Use the API as documented and do not get around its limits ([API terms](https://developers.google.com/terms)) | One account and one client. The app waits longer after each refusal |
| Do not put client credentials in public code ([OAuth policies](https://developers.google.com/identity/protocols/oauth2/policies)) | None is in this repository. You make your own, or whoever builds the app sets one for the build |
| Sign in with a real browser, not an embedded one; store tokens encrypted (same page) | Your default browser; the token is in Windows Credential Manager, which encrypts it |
| The full `drive` scope is *restricted* ([scopes](https://developers.google.com/workspace/drive/api/guides/api-specific-auth)) | A [Personal mode](https://support.google.com/cloud/answer/15549945) project needs no review, as only its owner can sign in |
| Limits ([quotas](https://developers.google.com/workspace/drive/api/guides/limits)) | 325,000 units per minute per user. 750 GB of uploads a day is documented for Workspace accounts; expect it on personal ones too |

What could cause trouble:

- **Do not make several accounts or projects to get more space or quota.** That is what the rules
  on circumvention are about.
- **Do not use the drive to stream or share files publicly** on a large scale.
- **Giving the app to other people** is a different case. Either they each make their own client, or
  you build one in; see [One key for everyone](#one-key-for-everyone).
- Do not link a billing account to the project. Without one, Google documents that use is never
  charged, only slowed down.

## Setting up

1. Run `gdrive2drive_0.1.0_x64-setup.exe`. Windows warns about it, as it is not signed.
2. Start GDrive2Drive. If WinFsp is missing, choose **Install WinFsp** and allow it.
3. Choose **Open Google's page**. Choose **Desktop app**, **Continue**, then **Download JSON**.
   Google offers that file only once.
4. Choose **Choose file…**, pick the file, and finish in the browser. Use the account that made the
   key; Google refuses any other. The file can be deleted after.
5. If the app then shows **One last step**, choose **Open Google's page**, **Enable**, and go back
   to choose **Continue**. The drive mounts by itself.

To start it with Windows, turn on **Start when I log in to Windows**.

### One key for everyone

Google has no way for an app to make the key for its user. With a key built in, users only see
**Sign in with Google**:

```powershell
$env:GDRIVE2DRIVE_CLIENT_ID = "….apps.googleusercontent.com"
$env:GDRIVE2DRIVE_CLIENT_SECRET = "…"
cargo packager --release
```

- A Personal mode key does not work for this: only its owner can sign in. It takes a separate
  project of the type *External*.
- Until Google has [verified](https://support.google.com/cloud/answer/13463073) the app, users see an
  "unverified app" warning, and only
  [100 people](https://support.google.com/cloud/answer/7454865) can ever sign in. Google accepts that
  for [people you know personally](https://developers.google.com/identity/protocols/oauth2/production-readiness/restricted-scope-verification).
- While the project is in *Testing*, sign-ins
  [end after 7 days](https://support.google.com/cloud/answer/15549945).
- For the public, verification needs a home page, a privacy policy and a video, and may need a yearly
  security assessment.
- Anyone can read the key out of the program. Google expects that of desktop apps, but never put it
  in public code. All users share the project's quota.

### Updates

The window's **Updates** card looks for a newer release of this project on GitHub. With **Update
automatically** on, which it is at first, the app looks at its start and once a day, downloads the
installer, and installs it the next time the app starts, before it mounts the drive. **Update and
restart** does it at once. Only a copy made by the installer updates itself.

## Good to know

- **Docs, Sheets and Slides appear as `.url` files** that open in the browser. They are links:
  *moving* one off the drive puts the real document in Google's trash and leaves you the link. Use
  Google's own download to get a copy.
- **Shortcuts open what they lead to**, as a file or a folder, also if others share it with you.
  Saving changes the real file. Deleting, renaming or moving the shortcut leaves the real one alone,
  but deleting something *inside* a shortcut's folder deletes it for everyone. Programs that go
  through links when they move or clean up, such as `robocopy /MOVE`, do that too. A shortcut to
  something that is gone is a `.url` file.
- Two files in one folder can have the same name on Google Drive. Here the newer one gets a mark
  before its extension, such as `a [x1y2z3].txt`. Characters that Windows does not allow look like
  similar ones: `a:b` is `a：b`. Google keeps the real names.
- *My Drive* is shown. *Shared with me*, shared drives and *Computers* are not.
- Deleted files go to Google Drive's trash.
- What changes elsewhere is seen after up to a minute, also in Explorer windows that are open. If a
  file is changed here and elsewhere at the same time, the last upload wins; Google keeps the version
  before in the file's history.
- Reading fetches only the parts that are read. Changing part of a file fetches all of it first, as
  Google takes only whole files.
- Two files upload at a time, each with a progress bar, its speed and the time left in the window; the
  others wait in the queue below them. An upload begins about 5 seconds after a file is closed. To
  change how many go at once,
  see `UPLOADS_AT_ONCE` in `src/vfs.rs`: more is faster for many small files.
- Files you save are kept on disk until they are uploaded, also through a crash or restart. The
  window lists them. The cache can exceed its limit while it holds those.
- What was read or saved stays in the cache over a restart, and is used again if Google still has the
  same content. What was not used for longest goes first when the limit is reached.
- A file that was changed here but deleted elsewhere before its upload is not lost: it is uploaded as
  a new file in the main folder, and the log says so.
- **Uploaded today** and its cells, one for each day, count finished uploads from this PC, each time a
  file is saved. The color gets stronger at 10 MB, 100 MB, 1 GB and 5 GB a day. About a year is kept in
  `uploaded.json`.
- **Theme** sets the window to light or dark, or lets it follow Windows.
- The app refuses to sign out while files wait for upload. If you are asked to sign in again, use
  the same account: waiting files go to whichever account is signed in.
- This is no backup. A file deleted on the drive is deleted in Google Drive.

## Troubleshooting

| What you see | What to do |
|---|---|
| WinFsp is missing | Install it from the window, or from <https://winfsp.dev> |
| "Drive G: is already in use" | Unmount, choose another letter, mount |
| "Google Drive cannot be reached" | Nothing: it keeps trying, with pauses of up to 5 minutes |
| "Google no longer accepts the saved sign-in" | Sign in again with the same account |
| "The Google Drive API is off" | Enable it in the project (step 5). It can take some minutes to work |
| `client_user_mismatch` in the browser | Sign in with the account that made the project |
| "… cannot be uploaded" | See the reason in the message. The file stays on this PC and is tried again |
| Programs run as administrator do not see the drive | Windows gives them drives of their own; run them normally |

The log is `%LOCALAPPDATA%\GDrive2Drive\app.log`. It can contain file names, never tokens.

Before uninstalling, sign out in the app: uninstalling leaves the sign-in and the cache in
`%LOCALAPPDATA%\GDrive2Drive`, as the cache may hold files that are not uploaded. You can also
remove the app's access at <https://myaccount.google.com/connections>.

## Security

- The token and the client secret are one entry in Windows Credential Manager, which encrypts it for
  your Windows account. Programs running as you can read it, as with any program that remembers a
  sign-in.
- Signing in listens on 127.0.0.1 until the browser comes back, and takes only the answer that
  belongs to it (`state` and PKCE). Nothing listens after that.
- The cache is not encrypted.
- The window shows only part of your email address, and the app does not store or log it.
- An update comes over HTTPS from this project's releases only, and must match the SHA-256 that GitHub
  gives for it. That finds a damaged file, not a bad release: **whoever can publish a release here can
  run a program on the PC of every user.** Protect the GitHub account with two-factor sign-in, and
  turn on *Enable release immutability* in the repository's settings.

[TERMS.md](TERMS.md) and [PRIVACY.md](PRIVACY.md) are also in the window. They describe what the app
does today: keep them true when it changes, and have them checked before giving the app to the public.

## Building

Needs Windows 10 or 11, Rust 1.89+ with the MSVC tools, and WinFsp to mount.

```powershell
cargo run
cargo test                      # no network or WinFsp needed
cargo test -- --include-ignored # also mounts drives, opens a localhost page, asks GitHub

cargo install cargo-packager --locked
cargo packager --release        # installer in target\installer
```

### Publishing a version

1. Set the same new version, such as `0.2.0`, in `Cargo.toml` and `Packager.toml`.
2. Run the tests and `cargo packager --release`.
3. On GitHub, make a release with the tag `v0.2.0` and attach
   `target\installer\gdrive2drive_0.2.0_x64-setup.exe` under that name. Drafts and pre-releases are not
   offered to users.

The tests never reach Google: `src/fake.rs` is a small Google Drive on this PC, which can also lose
answers, cut connections and refuse. The most telling test does the same random work on the mounted
drive and on an ordinary folder, with a failing network and restarts in between, and compares. Try
other work with `$env:G2D_SEED = 42; cargo test ordinary_folder -- --ignored`.

| File | Responsibility |
|---|---|
| `src/supervisor.rs` | The thread that decides: mounting, retrying, signing in and out, what the window shows |
| `src/winfsp.rs` | The drive letter: what Windows asks, by way of WinFsp |
| `src/vfs.rs` | Folders, the cache, the upload queue, and changes made elsewhere |
| `src/drive.rs`, `src/sign_in.rs` | The Google Drive API; signing in with the browser |
| `src/http.rs` | HTTPS, with Windows' own WinHTTP |
| `src/update.rs` | Finding, downloading and installing a new version |
| `src/win.rs` | Credential Manager, the Run key, drive letters, hashes |
| `src/gui.rs`, `src/main.rs` | The window; the tray icon and the single instance |

| Dependency | Version | License |
|---|---|---|
| cpui, cpui-desktop | 0.4.0 | Apache-2.0 |
| serde, serde_json, windows-sys | 1, 1, 0.59 | MIT or Apache-2.0 |
| WinFsp (installed separately) | 2.2 | GPLv3 with an exception for open source |

### What was taken from others

No code. [rclone](https://rclone.org) (MIT), which this app used at first, was the model for how a
drive should behave: cached writes, a delay before the upload, two uploads at a time, names that
Windows does not allow. From Tele2Drive came the idea of a tray icon with a window that can close, and
of looking for files that still wait before signing out.

## Measurements

Windows 11 Pro 26100, release build, 2026-12-20. The part that makes the drive was measured in a
process of its own, with **a stand-in for Google on the same PC, without encryption**: the speeds say
nothing about the internet.

| | Working set | Private memory |
|---|---|---|
| The app in the tray, nothing mounted | 18.2 MB | 2.5 MB |
| The drive, idle | 12.6 MB | 3.6 MB |
| The drive, peak while 400 MB are written and uploaded | 13.0 MB | |
| The drive, peak while 400 MB are fetched and read | 14.1 MB | |
| The drive, peak with 500 small files after that | 14.8 MB | |

In the app both are one process. The app in the tray used 0.000% of the CPU over 30 s. The program is
6.3 MB. With rclone, before, the whole took 40.6 MB in the tray and 33 MB on the disk.

## What has been tested

| | |
|---|---|
| Automatic, with real drives of WinFsp and a stand-in for Google | Reading, writing, changing parts, renaming, replacing, moving, deleting; names that Windows does not allow, and names that are there twice; memory-mapped files; PowerShell; 8 programs at once; the upload queue, its tries and going on after a cut; a full account; changes and deletions made elsewhere, also in an open Explorer window; shortcuts, and that deleting one spares what it leads to, with cmd, PowerShell, .NET and the engine behind Explorer; the limit of the cache, and using it again after a restart or a kill; being offline; the app being killed with files that wait; a refused sign-in; signing in, also with the real browser; signing out |
| Automatic, random | About 110 runs of about 700 random steps each on the drive, and as many through a shortcut, compared with an ordinary folder, with network failures and restarts |
| Tested before the app had its own file system | The title bar's buttons; closing the window; a second launch; installing, uninstalling, and a whole update from a local file |
| Tested with GitHub | Asking for the latest release; downloading a file and checking its SHA-256 |
| With the real Google Drive, once, 2026-12-20 | Files of 0 bytes to 20 MB: uploading, fetching them again without the cache, changing the middle, replacing, renaming, moving, deleting; the cache after a restart; shortcuts to a file and to a folder. `$env:G2D_REAL = 1; cargo test real_google -- --ignored` does it again in one folder of its own, which ends in the trash |
| **Not tested yet** | Files over 2 GB; deleting a shortcut by hand in Explorer; a whole update from a GitHub release; sleep and resume; logging in with autostart; days of running |
