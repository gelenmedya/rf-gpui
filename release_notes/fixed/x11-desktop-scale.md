gpui_platform_linux: On X11, follow the scale the desktop publishes through
XSETTINGS when `Xft.dpi` is not set, instead of guessing it from the monitor's
physical size. Windows are no longer oversized on laptops running Xfce at its
default settings.
