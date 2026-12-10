# Enable Binder IPC on Ubuntu Linux

> **Note**: This guide is community-contributed and may require adjustments for your specific system configuration. Please test in a safe environment first.

Ubuntu Linux does not enable Binder IPC by default. Here are methods to enable it:

## Method 1: Check Existing Kernel Support

Some Ubuntu kernels already include binder support. Check your current kernel first:

```bash
# Check if binder is available in your kernel
$ grep -E "(ANDROID|BINDER)" /boot/config-$(uname -r)
```

If you see `CONFIG_ANDROID_BINDER_IPC=y` or `=m`, binder support is already available. Skip to the [Verification](#verification) section.

## Method 2: Build Custom Kernel

If your kernel does not include binder support, you can build a custom kernel:

```bash
# Install build dependencies
$ sudo apt install build-essential libncurses-dev bison flex libssl-dev libelf-dev

# Download kernel source (replace version as needed)
$ wget https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.12.tar.xz
$ tar -xf linux-6.12.tar.xz
$ cd linux-6.12

# Use current kernel config as base
$ cp /boot/config-$(uname -r) .config

# Configure kernel with binder support
$ make menuconfig

# Navigate to: Device Drivers -> Android
# Enable (a kernel before 6.0 also needs CONFIG_ANDROID=y):
# CONFIG_ANDROID_BINDER_IPC=y
# CONFIG_ANDROID_BINDERFS=y

# Build and install
$ make -j$(nproc)
$ sudo make modules_install
$ sudo make install
$ sudo update-grub
$ sudo reboot
```

## Verification

After enabling binder support, verify it's working:

```bash
# Check if binderfs is supported
$ grep binderfs /proc/filesystems

# Test creating a binder device (requires rsbinder-tools)
$ cargo install rsbinder-tools
# Create the `binder` group and put yourself in it (log out and back in,
# or use `newgrp binder`, for the membership to take effect)
$ sudo groupadd -f binder
$ sudo usermod -aG binder "$USER"

# Create the device, owned by that group. The node's mode is the only gate
# on who may speak binder at all, so it defaults to 0600 (root only).
$ sudo rsb_device binder --group binder --mode 0660
```

## Troubleshooting

### Common Issues:

1. **Module not found**: Ensure your kernel was built with binder support enabled
2. **Permission denied**: Make sure you're using sudo for device creation
3. **Kernel too old**: The binder driver has been in mainline since kernel 3.19, but binderfs (used by `rsb_device`) requires kernel 5.0+

### Getting Help:

- Check dmesg for kernel messages: `dmesg | grep -i binder`
- Verify binder is enabled in the kernel config: `grep -E "(ANDROID|BINDER)" /boot/config-$(uname -r)`
  (note: `binder_linux` is the out-of-tree Anbox DKMS module — `modprobe binder_linux` does not apply to a kernel built with the options above)
- Check system logs: `journalctl -f`

## References

- [Ubuntu Mainline Kernels](https://wiki.ubuntu.com/Kernel/MainlineBuilds)
- [Linux Kernel Binder Documentation](https://www.kernel.org/doc/html/latest/admin-guide/binderfs.html)
