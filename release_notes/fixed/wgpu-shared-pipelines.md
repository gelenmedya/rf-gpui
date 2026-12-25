gpui_renderer_wgpu: Windows share their render pipelines. Each window built its own set up to
three times while it opened, which held up the whole app for tens of milliseconds.
