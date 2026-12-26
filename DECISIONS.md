# Decisions of the Rust rewrite (2.0)

PhoneCam 1.x was C++ (Windows), Java Swing (Linux) and Java (Android). Version 2.0 speaks the
same network protocol, so a 1.x phone works with a 2.0 PC and the other way round.

## 1. One desktop program for Windows and Linux
The window, the server and the settings are shared. `platform/windows` and `platform/linux` are
chosen at compile time and have the same function names; there is no trait, because only one of
them exists in a build.

## 2. The port is free as soon as the window closes
Two causes of "port already in use" after a restart:
- Windows: the adb daemon that PhoneCam starts inherited the listening socket and kept it after
  PhoneCam closed. Rust's sockets are not inheritable. If an adb started by 1.x still holds the
  port, PhoneCam stops that adb and tries again every second.
- Linux: the Java version turned `SO_REUSEADDR` off, so the port stayed in TIME_WAIT. Rust's
  `TcpListener` turns it on.

1.x set `SO_EXCLUSIVEADDRUSE` on Windows. 2.0 does not: it only keeps out other programs of the
same user, and it can delay a restart, which was the bug.

## 3. adb cannot block the program
adb's output is read on its own thread with an 8 second limit, because a daemon that inherits
the pipe never closes it.

## 4. Linux still uses ffmpeg and v4l2loopback
There is no virtual camera API on Linux without a kernel module, and ffmpeg brings the hardware
decoders. The program replaces the jar with one file and no Java.

## 5. The phone app uses Camera2 through JNI
The NDK camera API has no constrained high-speed session, and Samsung phones give 60 fps to other
apps only through that. The app is Rust, with one small Java class (`Callbacks.java`), because
Camera2 callbacks have to extend a Java class.
A NativeActivity gets no text from the soft keyboard, so the manual address has its own number pad:
an IPv4 address can be entered, a computer name (possible in 1.x) cannot.

## 6. Setup
The Windows program copies itself to Program Files and registers the cameras, the Start menu entry
and the uninstall entry with one administrator prompt. A download never replaces a newer version.

## 7. Behaviour was recorded before it was replaced
The H.264 patch is compared with 455 answers recorded from the C++ code, and the camera DLL with
the pictures and media types of the C++ DLL. The `rust-anything` skill's rules were followed, but
not its automatic flow: that handles command line tools, HTTP servers and libraries, and PhoneCam
is a window, a COM server and a phone app.
