<div align="center">
  <h1 align="center">waydeck</h1>
  <p align="center">A Wayland-based game streaming server — no monitor required, native resolution &amp; refresh rate for every device, compatible with Moonlight.</p>
  <p align="center">English | <a href="README.zh.md">中文</a></p>

  <img src="https://img.shields.io/badge/License-MIT%20%7C%20Apache--2.0-green" alt="License">
  <img src="https://img.shields.io/badge/Wayland-Native-FFBC00" alt="Wayland">
  <img src="https://img.shields.io/badge/Linux-x86__64-informational" alt="Linux x86_64">
  <img src="https://img.shields.io/badge/Rust-Server-000000" alt="Rust">
  <img src="https://img.shields.io/badge/Moonlight-Compatible-5865F2" alt="Moonlight Compatible">
  <br>
  <a href="https://github.com/waydeck-dev/waydeck/stargazers"><img src="https://img.shields.io/github/stars/waydeck-dev/waydeck.svg" alt="GitHub stars"></a>
</div>

---

<table align="center">
  <tr>
    <td align="center" valign="bottom">
      <img src="./docs/images/demo-iphone.jpg" height="290" alt="Streaming Genshin Impact full screen on iPhone">
      <br><sub>iPhone — full-screen game streaming at native aspect ratio</sub>
    </td>
    <td align="center" valign="bottom">
      <img src="./docs/images/demo-macbook.jpg" height="290" alt="Streaming Arch Linux KDE Plasma desktop on MacBook Air">
      <br><sub>MacBook Air — native-resolution Linux desktop &amp; gaming session</sub>
    </td>
  </tr>
</table>

**waydeck** is a game streaming server designed for Linux hosts that turns your PC into a ready-to-play gaming host for any screen. Blending the spirit of *droiddeck* and *waydroid*, it runs on Wayland so your games stream smoothly to phones, tablets, laptops, and TVs with zero monitor setup.

## Features

- **No Monitor Required** — Stream directly from a Linux host without connecting a physical display or dummy plug. Your host desktop stays completely undisturbed.
- **Native Resolution & Refresh Rate** — Automatically adapts to any client device — Mac, iPhone, Android phone, or tablet — rendering and streaming at the screen's native resolution and refresh rate.
- **Optimized for Gaming** — Built for smooth frame pacing, crisp visuals, responsive keyboard/mouse/controller input (including vibration), and low-latency audio.
- **Works with Moonlight** — Connect right away using Moonlight on macOS, Windows, Linux, iOS, Android, and TV.
- **Simple Web Management & Pairing** — Pair new devices, check status, and launch apps or full desktop sessions easily from a built-in web interface.
- **Ready for Big Picture & Desktop** — Switch smoothly between Steam Big Picture, individual games, and a full Linux desktop session.

## Quick Start

> Source code and prebuilt packages are being prepared for public release.

Once running on your Linux host:

1. Start the **waydeck** server.
2. Open **Moonlight** on your phone, tablet, laptop, or TV and select the host.
3. Enter the 4-digit pairing PIN via the web UI or command line, then pick an app or desktop session to start playing.

## Supported Clients

| Platform | Client |
| --- | --- |
| macOS / Windows / Linux | Moonlight |
| iOS / iPadOS | Moonlight |
| Android Phone / Tablet / TV | Moonlight |

## License

Dual-licensed under `MIT OR Apache-2.0`.
