<div align="center">

<img src="assets/icon-256.png" width="96" alt="">

# Halo Clipper

**Clip it. Edit it. Share it.**

A fast, free video editor for gameplay highlights, TikToks and Discord clips.<br>
No account, no watermark, no ads.

<a href="https://github.com/BeLikeBrett/halo-clipper/releases/latest/download/Halo-Clipper-Setup.exe"><img src="docs/images/download-windows.png" width="260" alt="Download for Windows"></a>
&nbsp;
<a href="https://github.com/BeLikeBrett/halo-clipper/releases/latest/download/halo-clipper-linux-x86_64"><img src="docs/images/download-linux.png" width="260" alt="Download for Linux"></a>

[What's new](CHANGELOG.md) · [User guide](docs/GUIDE.md) · [Report a problem](https://github.com/BeLikeBrett/halo-clipper/issues/new?template=bug_report.yml)

<br>

<img src="docs/images/advanced.webp" alt="Halo Clipper with gameplay, a facecam, a title and music on the timeline">

</div>

## Grab a clip in seconds

Open a recording, mark where the good part starts and ends, and export. When the
cut allows it, Halo Clipper copies the video instead of re-encoding it, so you
lose no quality.

<img src="docs/images/simple-clip.webp" alt="Simple Clip with a start and end point marked on a recording">

## Turn it into a real edit

Switch to **Advanced** for a full timeline. Stack gameplay, a facecam, pictures,
titles and music, then drag, trim and split until it feels right.

- **Titles** in 11 fonts, with outlines, gradients and animations
- **Clip effects** such as fade, snap zoom, whip and flash
- **Speed, volume and opacity** for every clip
- **Save your edit** and pick it up again later

## Ready for TikTok, Reels and Shorts

Pick 9:16 and your project becomes vertical. Move and resize each video right on
the preview, and fill any empty space with a color or a blurred background.

<img src="docs/images/vertical.webp" alt="A vertical 9:16 edit with a facecam above the gameplay">

## Fits in Discord the first time

Choose your Discord upload limit: 20 MB, 50 MB or 500 MB. Halo Clipper picks the
quality that fits and keeps the file under it.

<p align="center"><img src="docs/images/discord-export.webp" width="560" alt="Export window set to Discord's free 20 MB limit"></p>

It exports with your NVIDIA, AMD or Intel graphics card when it can, and falls
back to the processor when it can't.

## Install

**Windows 10 or 11 (64-bit).** Run
[Halo-Clipper-Setup.exe](https://github.com/BeLikeBrett/halo-clipper/releases/latest/download/Halo-Clipper-Setup.exe).
Everything it needs is included, and it doesn't ask for administrator access.
Windows may show a "Windows protected your PC" message because the installer isn't
signed with a paid certificate. Choose **More info**, then **Run anyway**.
There is also a [portable ZIP](https://github.com/BeLikeBrett/halo-clipper/releases/latest/download/Halo-Clipper-windows-x86_64.zip).

**Linux (Ubuntu 24.04 or newer, Arch, HaloOS).** Install the video libraries, then
run the download:

```sh
sudo apt install ffmpeg libmpv2 mpv     # Ubuntu and Debian
sudo pacman -S ffmpeg mpv               # Arch

chmod +x halo-clipper-linux-x86_64
./halo-clipper-linux-x86_64
```

Halo Clipper tells you when a new version is out, and you decide when to install it.

## Good to know

**Is it really free?** Yes. It's open source under the [MIT License](LICENSE).

**Do my videos get uploaded?** No. Editing and exporting happen on your computer.
The only thing the app does online is check GitHub for updates, and you can turn
that off.

**Something broke?** Choose **Send logs…** in the Halo Clipper menu and describe
what happened. It saves a report to your Desktop, which you can attach to a
[new issue](https://github.com/BeLikeBrett/halo-clipper/issues/new?template=bug_report.yml).

---

<sub>Want to build it yourself? See [Development](docs/DEVELOPMENT.md). Bundled
software keeps its own licenses, listed in the [third-party notices](THIRD-PARTY-NOTICES.md).
Screenshots show cropped footage from [Charge](https://studio.blender.org/projects/charge/)
and [WING IT!](https://studio.blender.org/projects/wing-it/) by Blender Studio,
[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).</sub>
