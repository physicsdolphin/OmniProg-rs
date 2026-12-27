# Linux USB permissions for XTW-5 / XTW-5F and CH341A

The XTW-5/XTW-5F (`1a86:1001`) and CH341A/CH341B (`1a86:5512`) are accessed
directly from userspace through interface 0 with no kernel driver. Do not run
OmniProg as root and do not use `0666`.

## Desktop session (recommended)

Install the udev rules for the programmers you use:

```sh
sudo install -m 0644 packaging/linux/udev/99-omniprog-xtw5.rules /etc/udev/rules.d/
sudo install -m 0644 packaging/linux/udev/99-omniprog-ch341a.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules
# Replug the programmer, or re-trigger the devices:
sudo udevadm trigger --subsystem-match=usb --attr-match=idVendor=1a86
```

`TAG+="uaccess"` gives the active local seat user an ACL when the device is
plugged in. It has no effect on headless systems without an active seat.

## Headless session or no desktop seat

Create a dedicated group, add your user, and install the group rule instead:

```sh
sudo groupadd --system omniprog
sudo usermod -aG omniprog "$USER"
sudo install -m 0644 packaging/linux/udev/headless/99-omniprog-xtw5.rules /etc/udev/rules.d/
sudo install -m 0644 packaging/linux/udev/headless/99-omniprog-ch341a.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=usb --attr-match=idVendor=1a86
```

Log out and back in (or run the tool with `sg omniprog -c '...'`) so the new
group applies, then replug the device. The node becomes `root:omniprog 0660`.
Only interface 0 is claimed by OmniProg; the other XTW-5 interfaces are left untouched.
