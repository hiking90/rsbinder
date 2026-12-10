# Android Build Environment Setup

What you need to build and test **rsbinder** on Android: the SDK for `adb` and the emulator, the NDK for the native toolchain, and `cargo-ndk` to drive them from cargo.

## Prerequisites

### Android SDK Installation

You need to install the Android SDK which includes essential tools like `adb` (Android Debug Bridge) and other platform tools required for Android development.

#### Method 1: Android Studio (Recommended)
Download and install Android Studio, which includes the Android SDK:
- [Android Studio Download](https://developer.android.com/studio)

#### Method 2: Command Line Tools Only
If you prefer a minimal installation:
1. Download Command Line Tools from [Android Developer Downloads](https://developer.android.com/studio#command-tools)
2. Extract and set up the SDK manager

### Required SDK Components

Install the following SDK components using the SDK Manager:

```bash
# Install platform-tools (includes adb)
$ sdkmanager "platform-tools"

# Install emulator (for testing)
$ sdkmanager "emulator"

# Install system images for testing (choose your target API levels)
$ sdkmanager "system-images;android-30;google_apis;x86_64"
$ sdkmanager "system-images;android-34;google_apis;x86_64"
```

### Android NDK Installation

The Android NDK (Native Development Kit) is required for building native Rust code for Android.

#### Method 1: Through Android Studio
- Open Android Studio
- Go to Tools → SDK Manager → SDK Tools
- Check "NDK (Side by side)" and install

#### Method 2: Command Line Installation
```bash
# Install specific NDK version
$ sdkmanager "ndk;26.1.10909125"
# Check for the latest available version:
$ sdkmanager --list | grep ndk
```

> Use **r27 or later** if you target a device or emulator image with 16 KB
> memory pages (Android 15 and up). Earlier NDKs link binaries such an image
> refuses to load. CI builds with r26c and runs its emulator tests with r25c,
> which is fine for the 4 KB images it runs.

#### Method 3: Direct Download
Download from the [NDK Downloads page](https://developer.android.com/ndk/downloads) and extract manually.

### Environment Setup

Set up environment variables in your shell profile (`.bashrc`, `.zshrc`, etc.):

```bash
# Android SDK
export ANDROID_HOME=$HOME/Android/Sdk  # Linux
# export ANDROID_HOME=$HOME/Library/Android/sdk  # macOS

# Android NDK (replace with your installed version)
export ANDROID_NDK_ROOT=$ANDROID_HOME/ndk/<your-ndk-version>
export NDK_HOME=$ANDROID_NDK_ROOT

# Add tools to PATH
export PATH=$PATH:$ANDROID_HOME/cmdline-tools/latest/bin
export PATH=$PATH:$ANDROID_HOME/platform-tools
export PATH=$PATH:$ANDROID_HOME/emulator
```

### Rust Toolchain Setup

#### Install cargo-ndk
```bash
$ cargo install cargo-ndk --version "^3.0"
```

#### Add Android targets
```bash
$ rustup target add aarch64-linux-android
$ rustup target add x86_64-linux-android
$ rustup target add armv7-linux-androideabi
$ rustup target add i686-linux-android
```

## Building rsbinder for Android

### Basic Build Commands

```bash
# Build for ARM64 (most common for modern Android devices)
$ cargo ndk -t aarch64-linux-android --platform 29 build --release

# Build for x86_64 (emulator)
$ cargo ndk -t x86_64-linux-android --platform 29 build --release

# Build all targets
$ cargo ndk -t aarch64-linux-android -t x86_64-linux-android --platform 29 build --release
```

rsbinder supports API 29 (Android 10) and newer, so link with `--platform 29` or higher (up
to your app's `minSdkVersion`). Without `--platform` cargo-ndk links for API 21, whose libc lacks
functions rsbinder calls (`process_vm_readv`), and the link fails with an undefined symbol.

### Using envsetup.sh Helper Scripts

The **rsbinder** project provides a comprehensive `envsetup.sh` script with helpful functions for Android development:

```bash
# Source the environment setup
$ source ./envsetup.sh
```

#### Available Functions

**`ndk_prepare`**: Sets up the Android device for testing
- Roots the device using `adb root`
- Creates the remote directory on the device (`/data/rsbinder` by default)
- Prepares the environment for file synchronization

```bash
$ ndk_prepare
```

**`ndk_build`**: Builds the project for Android
- Reads configuration from `REMOTE_ANDROID` file
- Builds both debug binaries and test executables
- Uses `cargo ndk` with the specified target architecture

```bash
$ ndk_build
```

**`ndk_sync`**: Synchronizes built binaries to Android device
- Pushes all executable files to the device
- Uses `adb push` to transfer files to the remote directory
- Automatically detects executable files in the target directory; the test
  binaries are found with `jq`, so install it first

```bash
$ ndk_sync
```

The `envsetup.sh` script also provides functions for remote Linux testing (`remote_sync`, `remote_shell`, `remote_test`) and publishing (`publish`, `publish_dry_run`). These are intended for project maintainers and advanced development workflows.

### Configuration File: REMOTE_ANDROID

Edit the `REMOTE_ANDROID` file in the project root to configure your Android target;
the repository ships it set for arm64.
It must contain **exactly three bare lines** in this order — the cargo-ndk target,
the Rust target architecture, and the remote directory on the device. The file is
read line by line, so do **not** add inline comments or blank lines:

```text
arm64-v8a
aarch64
/data/rsbinder
```

That is the configuration for ARM64 devices (most modern Android phones). For
the x86_64 emulator:

```text
x86_64
x86_64
/data/rsbinder
```

## Testing on Android

### Device Setup
1. Enable Developer Options on your Android device
2. Enable USB Debugging
3. Connect device via USB and authorize debugging

### Running Tests
```bash
# Complete build and test workflow
$ source ./envsetup.sh
$ ndk_prepare      # Set up device
$ ndk_build        # Build binaries and tests
$ ndk_sync         # Push to device

# Test executables will be available in /data/rsbinder/
```

### Emulator Testing
```bash
# Create and start an emulator
$ avdmanager create avd -n test_device -k "system-images;android-34;google_apis;x86_64"
$ emulator -avd test_device

# Build for emulator target
$ cargo ndk -t x86_64-linux-android --platform 29 build --release
```

## Troubleshooting

### Common Issues

**"adb not found"**: Ensure platform-tools is installed and in PATH
**"cargo-ndk not found"**: Install with `cargo install cargo-ndk --version "^3.0"`
**"No targets specified"**: Add Android targets with `rustup target add`
**"Permission denied on device"**: Run `adb root` or check device permissions

### Verification Commands
```bash
# Check SDK installation
$ sdkmanager --list_installed

# Check connected devices
$ adb devices

# Check available targets
$ rustup target list | grep android

# Test cargo-ndk installation
$ cargo ndk --version
```

