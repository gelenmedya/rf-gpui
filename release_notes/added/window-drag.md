gpui: `Window::start_window_drag`, `attach_to_window_drag` and `on_window_drag` let a window
follow the pointer and be dropped on another one, as when a browser tab is pulled out into a
window of its own. Wayland only (`xdg_toplevel_drag_v1`); elsewhere `start_window_drag`
returns `false`.
