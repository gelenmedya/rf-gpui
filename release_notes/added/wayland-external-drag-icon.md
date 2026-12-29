gpui_platform_linux: On Wayland, a drag offered to other applications shows its
view over them, as the compositor's drag icon. Custom platforms can ask for the
same picture with `PlatformWindow::needs_external_drag_icon` and receive it in
`PlatformWindow::set_external_drag_icon`.
A drag's view can ask `App::is_drag_outside_its_window` to draw itself differently
there.
