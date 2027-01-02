gpui_platform_windows: Give an app the browser's Back and Forward commands
(`WM_APPCOMMAND`) as the `back` and `forward` keys. Mouse utilities send them
for a button set to Back or Forward, and they did nothing.
