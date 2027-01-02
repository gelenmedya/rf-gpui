gpui: `Window::capture_paint` takes what a region paints as a `PaintSnapshot`,
and `Window::paint_snapshot` paints it scaled, moved and faded, also in later
frames, after its views are gone. Layout and hitboxes are not affected.
