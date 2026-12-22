<p align="center"><img src="assets/icon.png" width="96" alt=""></p>
<h1 align="center">UMTwallpaper</h1>
<p align="center">Lightweight video, GIF and photo wallpapers for Windows, written in Rust.<br>
<a href="#türkçe">Türkçe</a> · <a href="#english">English</a></p>

![UMTwallpaper](docs/images/screenshot.png)

## Türkçe

Video, GIF veya fotoğrafı pencereye sürükle, ekranını seç, **Duvar kağıdını uygula**'ya bas. Pencereyi
kapatabilirsin; duvar kağıdı tepsi simgesinden çalışmaya devam eder.

### Neden hafif?

- Videoyu ekran kartının ayrı video çözücüsü açar; kareler işlemciye kopyalanmaz.
- Ekran 200 Hz olsa bile 30 FPS video saniyede 30 kez çizilir.
- Masaüstü görünmüyorken (oyun, tam ekran, yan yana pencereler), ekran kilitli veya kapalıyken durur.
- Fotoğraf bir kez çizilir.
- Ayar penceresi ayrı bir süreçtir; kapanınca belleği geri verir. Tarayıcı motoru yoktur.
- İnternete bağlanmaz, veri toplamaz.

### Kurulum

[Releases](../../releases) sayfasından `UMTwallpaper.exe` dosyasını indirip kalıcı bir klasöre koy ve çalıştır.
Dosya imzalı olmadığı için Windows SmartScreen uyarı gösterebilir; `SHA256SUMS.txt` ile doğrulayabilirsin.

### Bilmen gerekenler

- Windows 10/11, 64 bit. Windows 11'de (24H2 sonrası masaüstü düzeni) test edildi; Windows 10 düzeni destekleniyor
  ama henüz denenmedi.
- H.264 MP4 her yerde çalışır. HEVC, AV1 ve VP9 için Microsoft Store'daki kodek eklentileri gerekebilir.
- Videolar sessizdir.
- Çok uzun ve büyük GIF'ler belleğe sığmaz ve işlemciyi yorar; MP4'e çevirmek çok daha hafiftir.
- **Kaldırma:** "Windows ile başlat"ı kapat, tepsiden Çıkış'ı seç, exe'yi ve `%APPDATA%\UMTwallpaper` klasörünü sil.

## English

Drag a video, GIF or photo into the window, pick a screen and press **Apply wallpaper**. You can close the
window; the wallpaper keeps running from the tray icon. The interface follows your Windows language (Turkish or English).

### Why it is light

- Videos are decoded by the graphics card's dedicated video engine; frames are never copied to the CPU.
- A 30 FPS video is drawn 30 times a second, even on a 200 Hz monitor.
- It stops while the desktop is hidden (games, full screen, tiled windows), locked or switched off.
- Photos are drawn once.
- The settings window is a separate process that frees its memory when closed. There is no browser engine.
- No network access, no telemetry.

### Install

Download `UMTwallpaper.exe` from [Releases](../../releases), put it in a permanent folder and run it. The file is
not code-signed, so SmartScreen may warn you; check it against `SHA256SUMS.txt`.

### Good to know

- Windows 10/11, 64-bit. Tested on Windows 11 with the desktop layout introduced in 24H2; the Windows 10 layout is
  supported but not tested yet.
- H.264 MP4 works everywhere. HEVC, AV1 and VP9 may need codec extensions from the Microsoft Store.
- Videos are silent.
- Very long, large GIFs do not fit in the cache and cost CPU; converting them to MP4 is much lighter.
- **Uninstall:** turn off "Start with Windows", choose Quit in the tray, then delete the exe and `%APPDATA%\UMTwallpaper`.

## Measurements

Ryzen 5 5500 (12 threads), RTX 3050, Windows 11, wallpaper on two monitors (1920×1080 and 1080×2560), 5-second samples
of the background process. CPU is the share of the whole processor. GPU load is what Windows reports, and it
reads higher while the card is in its low-power state.

| Wallpaper | CPU | GPU 3D | GPU video decoder | Memory |
|---|---|---|---|---|
| Photo | ~0% | 0% | 0% | 46 MB |
| 1080p 30 FPS video | 0.5% | 5% | 11% | 100 MB |
| 1080p 60 FPS video | 0.9% | 5% | 14% | 100 MB |
| 4K 30 FPS video | 0.6% | 12% | 41% | 181 MB |
| 720p GIF, 40 frames | ~0% | 6% | 0% | 53 MB |
| Any video, desktop hidden | ~0% | 0% | 0% | 79 MB |

A 1080p video looks the same as 4K on a 1080p monitor and costs far less.

## Development

```
cargo test
cargo build --release
```

Needs Rust 1.92+ and the Visual Studio C++ build tools. `UMT_DATA_DIR` overrides the settings folder, and
`umtwallpaper.exe --quit` stops the background process. See [SECURITY.md](SECURITY.md) for reporting vulnerabilities.

[MIT](LICENSE)
