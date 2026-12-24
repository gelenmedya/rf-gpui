gpui_platform_linux: On Wayland, a drag that carries files is handed to the
compositor as soon as it starts, not when the pointer leaves the window. A key
binding that switched the workspace before the pointer left (the compositor
then took the press's hold away) left the drag inside the window: it could not
reach the application on the other workspace, and the next click dropped the
files there. Over its own window the drag is restored as before, at once
rather than after a round trip through a pipe, where the pointer was when the
compositor took it (Hyprland reports that first position as the middle of the
window). A release that comes before the compositor took the drag drops it in
the window.
