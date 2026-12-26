# PhoneCam

**[Magyar](#magyar) · [English](#english)**

Use your Android phone's camera as a low-latency webcam on Windows 11 and Linux (Discord, OBS,
Teams, Zoom, browsers). / Android telefon kamerája alacsony késésű webkameraként Windows 11-en
és Linuxon.

## Letöltés / Download

[**Legfrissebb kiadás / Latest release**](../../releases/latest)

| Fájl / File | Hova / Where |
|---|---|
| `PhoneCam.exe` | Windows 11 PC (nem kell mellé semmi / nothing else needed) |
| `PhoneCam.apk` | Android telefon/tablet (Android 11+) / Android phone or tablet |
| `PhoneCam-linux` | Linux PC, x86-64 (lásd lent / see [Linux](#linux)) |

## Linux

```sh
# Debian/Ubuntu (Fedora: sudo dnf install ffmpeg v4l2loopback,
# Arch: sudo pacman -S ffmpeg v4l2loopback-dkms)
sudo apt install ffmpeg v4l2loopback-dkms
chmod +x PhoneCam-linux
./PhoneCam-linux --setup   # egyszer / once: creates the "PhoneCam" camera (/dev/video42)
./PhoneCam-linux
```

HU: A Linuxos program ugyanúgy működik, mint a Windowsos (felület, nyelv, a telefon vezérlése),
a kép a „PhoneCam” v4l2loopback kamerán jelenik meg, amit egyszerre több program is használhat.
A kamera csak akkor látszik az appokban, amíg a PhoneCam fut.

EN: The Linux app works like the Windows one (UI, language, phone control); the video appears on
the "PhoneCam" v4l2loopback camera, which several programs can use at once. The camera is only
visible to apps while PhoneCam is running.

---

## Magyar

A telefon natív kamerája hardveres H.264/H.265 kódolással megy a PC-re Wi-Fi-n vagy
USB-n. A PC-n három valódi Windows virtuális kamera jelenik meg (**PhoneCam**,
**PhoneCam 2**, **PhoneCam 3**). Alapból mind az első telefon képét adja, de kameránként más telefont is
választhatsz.

### Használat
1. **PC:** töltsd le és indítsd el a `PhoneCam.exe`-t. Első indításkor egyszer rendszergazdai
   jóváhagyást kér (UAC → Igen): ekkor a Program Files mappába másolja magát, bekerül a Start
   menübe, telepíti a virtuális kamerákat, és tűzfalszabályt ad hozzá. A Windows SmartScreen
   figyelmeztethet (nem aláírt program): „További információ” → „Futtatás mindenképp”.
   Utána a Start menü keresőjébe írt „pho” vagy „phone” megtalálja, a letöltött fájl törölhető.
   Frissítéshez elég az újabb `PhoneCam.exe`-t elindítani.
2. **Telefon:** telepítsd a `PhoneCam.apk`-t (engedélyezd az ismeretlen forrásból való
   telepítést), indítsd el, engedélyezd a kamerát.
3. Ugyanazon a Wi-Fi-n pár másodpercen belül magától csatlakozik. Ha nem, a PC ablakában
   látod a gép IP címét: írd be a telefonon a Beállítások → „PC IP címe” mezőbe.
4. Discordban / OBS-ben válaszd a **PhoneCam** kamerát.

- A kamerák mindig léteznek (újraindítás után is), így az OBS indításkor is megtalálja őket.
  Ha a program nem fut vagy nincs telefon, a kamera ezt felirattal mutatja.
- **Több program egyszerre:** a Windows egy kamerát egyszerre csak egy programnak ad, ezért
  van több: pl. Discordban a „PhoneCam”, OBS-ben a „PhoneCam 2”. A kamerák száma (1 és 8 között)
  a PC ablakában a + és − gombbal állítható.
- **Több telefon:** akárhány telefon csatlakozhat egyszerre, Wi-Fi-n és USB-n is. A PC ablakában
  minden kamerához kiválasztható, melyik telefon képét adja (alapból az elsőét). A telefon
  kártyáján választod ki, melyik telefon beállításait, vakuját és zoomját vezérled.
- **USB mód** (legkisebb késés): telefonon Fejlesztői beállítások → USB hibakeresés be,
  kábel be, RSA kulcs elfogadása, és a telefon magától USB-re vált.
- **Nyelv:** a PC ablak fejlécében HU/EN kapcsoló, a telefonon Beállítások → Nyelv.

### PC ablak
Élő előnézet, a telefon neve és akkuszintje, fps, bitráta, késés, hálózati RTT, dekódolás.
A telefon beállításai innen is állíthatók: kamera/lencse, felbontás, fps, kodek, bitráta,
stabilizálás, vaku és zoom. Tükrözés, 180°-os forgatás.

### Hibaelhárítás
- **Nem találja a PC-t:** a router kliens-izolációja blokkolhatja a keresést → írd be kézzel az IP-t.
- **Nem jelenik meg a kamera:** Windows 11 kell; Gépház → Adatvédelem → Kamera → asztali
  alkalmazások hozzáférése legyen bekapcsolva.
- **Eltávolítás:** Gépház → Alkalmazások → Telepített alkalmazások → PhoneCam.

---

## English

Your phone's native camera is encoded in hardware (H.264/H.265) and sent to the PC over Wi-Fi
or USB. The PC gets three real Windows virtual cameras (**PhoneCam**, **PhoneCam 2**,
**PhoneCam 3**). They all show the first phone by default, and you can pick another phone for
each camera.

### Usage
1. **PC:** download and run `PhoneCam.exe`. On the first start it asks for administrator
   approval once (UAC → Yes): it copies itself to Program Files, adds itself to the Start menu,
   and installs the virtual cameras and a firewall rule. Windows SmartScreen may warn (unsigned
   app): "More info" → "Run anyway". From then on, typing "pho" or "phone" in the Start menu
   finds it, and you can delete the download. To update, run the newer `PhoneCam.exe`.
2. **Phone:** install `PhoneCam.apk` (allow installing from unknown sources), open it and allow
   the camera.
3. On the same Wi-Fi it connects within a few seconds. If not, the PC window shows the PC's IP
   address: enter it on the phone under Settings → "PC IP address".
4. In Discord / OBS select the **PhoneCam** camera.

- The cameras always exist (also after a reboot), so OBS finds them at startup. When the
  program is not running or no phone is connected, the camera shows a message.
- **Several programs at once:** Windows gives a camera to one program at a time, that's why
  there are several: e.g. "PhoneCam" in Discord, "PhoneCam 2" in OBS. The number of cameras
  (1 to 8) is set with the + and − buttons in the PC window.
- **Several phones:** any number of phones can connect at once, over Wi-Fi and USB. In the PC
  window each camera can be given its own phone (the first one by default); the phone picker on
  the phone card selects which phone the settings, flash and zoom control.
- **USB mode** (lowest delay): enable USB debugging in the phone's Developer options, plug in
  the cable and accept the RSA key; the phone switches to USB by itself.
- **Language:** HU/EN switch in the header of the PC window; on the phone Settings → Language.

### PC window
Live preview, phone name and battery level, fps, bitrate, latency, network RTT, decoding.
The phone can be controlled from here: camera/lens, resolution, fps, codec, bitrate,
stabilization, flash and zoom. Mirror and 180° rotation.

### Troubleshooting
- **PC not found:** client isolation on the router can block discovery → enter the IP manually.
- **Camera missing:** Windows 11 is required; Settings → Privacy → Camera → let desktop apps
  access the camera.
- **Uninstall:** Settings → Apps → Installed apps → PhoneCam.

---

## Build / Fordítás

Rust 1.97+ ([workspace](crates), decisions: [DECISIONS.md](DECISIONS.md)).

```sh
# Windows (Visual Studio 2022 Build Tools, Android platform-tools for the embedded adb)
cargo build --release -p phonecam-vcam      # the virtual camera DLL, first
cargo build --release -p phonecam-desktop   # target/release/PhoneCam.exe
# Linux
cargo build --release -p phonecam-desktop   # target/release/PhoneCam
# Android (JDK 17+, Android SDK 35, NDK 28)
cd android && ./gradlew assembleRelease
```

| Crate | |
|---|---|
| `core` | protocol, H.264 low-latency patch, NV12 pictures |
| `shm` | shared memory between the Windows program and the cameras |
| `vcam` | `PhoneCamVCam.dll`, the Media Foundation virtual camera |
| `desktop` | the PC program for Windows and Linux |
| `android` | the phone app |

```
phone: Camera2 ──surface──> MediaCodec (HW H.264/H.265) ──TCP 47801──┐
                                                                     │  UDP 47800 beacon from the PC
Windows: PhoneCam.exe: receive → MF decoder (D3D11) → NV12 → shared memory
         → PhoneCamVCam.dll (loaded by the Windows Camera Frame Server) → Discord / OBS / browsers
Linux:   PhoneCam-linux: receive → ffmpeg → v4l2loopback → Discord / OBS / browsers
```
