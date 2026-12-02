# docdrop

Your iPad or iPhone as a drive in Windows Explorer, for putting files into apps: comics and manga
for a reader, videos for a player, documents for an editor. No Mac, no iTunes sync, nothing to
install on the device.

Plug the device in and it shows up as a drive with a folder for each app that shares files (the
same apps as **On My iPad** in the Files app). Drag folders in, make subfolders, rename, delete:
it works like any other drive.

```
iPad (Q:)
├── VLC\
└── yosh\
    └── Manga\
        └── Some Series\
            ├── Volume 01.cbz
            └── Volume 02.cbz
```

## Install

1. Install **Apple Devices** from the Microsoft Store (or iTunes). It brings Apple's USB driver.
   If it's missing, docdrop says so and opens its Store page for you.
2. Download `docdrop-…-setup.exe` from [Releases](https://github.com/the-database/docdrop/releases)
   and run it. It also installs [WinFsp](https://winfsp.dev), the driver that lets docdrop show a
   device as a drive.
3. Connect your iPad or iPhone, unlock it, and tap **Trust** if it asks.

docdrop sits in the notification area. Click its icon to open the drive; right-click for options.

## Good to know

- Only apps that turn on file sharing have a folder. That's Apple's rule, not docdrop's.
- Files land in an app only once they're fully copied, so an app never sees half a file.
- Copied files keep their original dates. Windows clutter (`Thumbs.db`, `desktop.ini`) stays behind.
- Over Wi-Fi: turn on **Show this iPad when on Wi-Fi** in Apple Devices once, with the cable in.
  docdrop then connects over Wi-Fi when the cable is out. It's handy for a few files but much
  slower (about 5 MB/s, against 70–100 over USB 3) and can drop out, so plug in for big copies.
- Settings live in `%APPDATA%\docdrop\docdrop.ini` (drive letter, USB or Wi-Fi, and more). The
  tray menu has **Edit settings…**.

## Command line

The installer also adds `docdrop.exe`, for scripts:

```
docdrop apps                                  apps that share files
docdrop ls --app yosh -r                      list an app's files
docdrop send "Some Series" --app yosh --to Manga
docdrop sync "D:\Manga\Some Series" --app yosh --to Manga --delete
docdrop get Manga --app yosh --to D:\Backup
docdrop mkdir / mv / rm / clean               organize
```

`docdrop --help` lists everything.

## Building

Needs Rust and WinFsp installed. `cargo build --release` builds `docdrop.exe`, `docdrop-tray.exe`
and `docdrop-mount.exe` (the drive from a console, for testing). The installer is built with
[Inno Setup](https://jrsoftware.org/isinfo.php) from `installer/docdrop.iss`; see
`.github/workflows/release.yml`.

## License

MIT. The installer includes WinFsp, unmodified, under its
[FLOSS exception](https://github.com/winfsp/winfsp/blob/master/License.txt).
