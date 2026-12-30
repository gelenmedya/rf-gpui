gpui: Redraw a window under a file drag from the platform only when the drag
enters or the hovered element changes. A view that follows the pointer during
such a drag needs to call `cx.notify()` in its `on_drag_move` listener.
