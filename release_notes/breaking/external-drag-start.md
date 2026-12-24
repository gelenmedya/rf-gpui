gpui: `PlatformWindow::can_start_external_drag` is replaced by
`PlatformWindow::external_drag_start`, which returns `ExternalDragStart`: a
platform says whether it takes a drag never, when the pointer leaves the
window, or as soon as the drag starts. Custom platforms that returned `true`
return `ExternalDragStart::OnLeavingWindow`.
