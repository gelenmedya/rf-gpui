gpui_platform_windows: Show opaque, Acrylic and Mica popups with their first frame to
avoid flashing an empty menu. On Windows, code constructing gpui::WindowParams
directly must pass the requested window_background from WindowOptions.
