gpui_platform_linux: Exit with code 1 and a one-line reason on standard error
when the display server can't be used at start, such as a Wayland compositor
without `wl_seat`. This was a panic with a backtrace.
