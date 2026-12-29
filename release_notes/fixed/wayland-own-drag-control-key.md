gpui_platform_linux: On Wayland, holding Control during an app's own file drag is
reported to its windows on compositors that keep the keyboard during a drag, such as
GNOME's, so a drop inside the app can copy instead of moving.
