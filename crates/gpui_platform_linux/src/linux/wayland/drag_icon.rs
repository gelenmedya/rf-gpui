//! The picture a drag shows while it is over other applications. The compositor moves it with the
//! pointer; over the window the drag came from, GPUI draws the drag's view itself and the picture
//! is hidden.

use std::{
    fs::File,
    io::Write as _,
    os::fd::{AsFd as _, FromRawFd as _},
};

use anyhow::Context as _;
use gpui::{BgraImage, Bounds, DevicePixels, Pixels, Point, Size, point, size};
use wayland_client::{
    Proxy as _,
    protocol::{wl_buffer, wl_shm, wl_surface},
};
use wayland_protocols::wp::viewporter::client::wp_viewport;

use crate::linux::Globals;

/// Where an icon stands and how large its buffer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DragIconLayout {
    /// The icon's top left relative to the pointer, in surface coordinates.
    offset: Point<i32>,
    /// In surface coordinates.
    size: Size<i32>,
    pub(super) buffer_size: Size<DevicePixels>,
}

impl DragIconLayout {
    /// `None` for an icon with nothing to show.
    pub(super) fn new(bounds: Bounds<Pixels>, scale: f32) -> Option<Self> {
        let offset = point(
            f32::from(bounds.origin.x).round() as i32,
            f32::from(bounds.origin.y).round() as i32,
        );
        let size = size(
            whole_length(f32::from(bounds.size.width), scale)?,
            whole_length(f32::from(bounds.size.height), scale)?,
        );
        Some(Self {
            offset,
            size,
            buffer_size: size.map(|length| DevicePixels((length as f32 * scale).round() as i32)),
        })
    }
}

/// The length of a surface that holds `length`: a surface is a whole number of units long, and a
/// little more of it is taken where that also makes a whole number of device pixels, since the
/// compositor would otherwise stretch the picture by a fraction of a pixel and blur it.
fn whole_length(length: f32, scale: f32) -> Option<i32> {
    if !(length > 0. && scale > 0.) {
        return None;
    }
    let shortest = length.ceil() as i32;
    let is_whole = |length: &i32| {
        let device_length = *length as f32 * scale;
        (device_length - device_length.round()).abs() < 0.01
    };
    Some(
        (shortest..shortest.saturating_add(20))
            .find(is_whole)
            .unwrap_or(shortest),
    )
}

/// The surface given to `wl_data_device.start_drag`. Destroyed with the drag.
pub(super) struct DragIcon {
    globals: Globals,
    surface: wl_surface::WlSurface,
    viewport: Option<wp_viewport::WpViewport>,
    /// What the surface shows. Kept until the next one is committed: the compositor may read it.
    buffer: Option<wl_buffer::WlBuffer>,
    /// Where the surface is now: a surface is told how far to move, not where to.
    offset: Point<i32>,
}

impl DragIcon {
    pub(super) fn new(globals: &Globals) -> Self {
        let surface = globals.compositor.create_surface(&globals.qh, ());
        let viewport = globals
            .viewporter
            .as_ref()
            .map(|viewporter| viewporter.get_viewport(&surface, &globals.qh, ()));
        Self {
            globals: globals.clone(),
            surface,
            viewport,
            buffer: None,
            offset: Point::default(),
        }
    }

    pub(super) fn surface(&self) -> &wl_surface::WlSurface {
        &self.surface
    }

    pub(super) fn show(
        &mut self,
        image: &BgraImage,
        layout: DragIconLayout,
        scale: f32,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            image.size() == layout.buffer_size,
            "the drag icon's picture does not have its size"
        );
        // Only a viewport can show a buffer at a scale that is not whole.
        anyhow::ensure!(
            self.viewport.is_some() || scale.fract() == 0.,
            "the compositor has no viewporter for a drag icon at scale {scale}"
        );
        self.commit(image.as_bytes(), layout, scale as i32)
    }

    /// Takes the picture away until the next [`Self::show`]. A transparent pixel does it: a drag
    /// icon without a buffer is unmapped, and compositors differ in whether it can come back.
    pub(super) fn hide(&mut self) {
        if self.buffer.is_none() {
            return;
        }
        let layout = DragIconLayout {
            offset: self.offset,
            size: size(1, 1),
            buffer_size: size(DevicePixels(1), DevicePixels(1)),
        };
        if let Err(error) = self.commit(&[0; 4], layout, 1) {
            log::warn!("Failed to hide the drag icon: {error:#}");
        }
    }

    fn commit(
        &mut self,
        pixels: &[u8],
        layout: DragIconLayout,
        buffer_scale: i32,
    ) -> anyhow::Result<()> {
        let buffer = self.create_buffer(pixels, layout.buffer_size)?;
        let moved = layout.offset - self.offset;
        if self.surface.version() >= wl_surface::REQ_OFFSET_SINCE {
            self.surface.attach(Some(&buffer), 0, 0);
            self.surface.offset(moved.x, moved.y);
        } else {
            self.surface.attach(Some(&buffer), moved.x, moved.y);
        }
        if let Some(viewport) = &self.viewport {
            viewport.set_destination(layout.size.width, layout.size.height);
        } else {
            self.surface.set_buffer_scale(buffer_scale);
        }
        self.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        self.surface.commit();
        self.offset = layout.offset;
        if let Some(previous) = self.buffer.replace(buffer) {
            previous.destroy();
        }
        Ok(())
    }

    fn create_buffer(
        &self,
        pixels: &[u8],
        size: Size<DevicePixels>,
    ) -> anyhow::Result<wl_buffer::WlBuffer> {
        let (width, height) = (size.width.0, size.height.0);
        let stride = width.checked_mul(4).context("the drag icon is too wide")?;
        let length = i32::try_from(pixels.len()).context("the drag icon is too large")?;
        anyhow::ensure!(
            length > 0 && stride.checked_mul(height) == Some(length),
            "the drag icon's pixels do not fill it"
        );
        let mut file = create_memory_file()?;
        file.write_all(pixels)
            .context("failed to write the drag icon")?;
        let pool = self
            .globals
            .shm
            .create_pool(file.as_fd(), length, &self.globals.qh, ());
        // Premultiplied, blue first in memory: what the renderer reads back.
        let buffer = pool.create_buffer(
            0,
            width,
            height,
            stride,
            wl_shm::Format::Argb8888,
            &self.globals.qh,
            (),
        );
        // The buffer keeps the memory.
        pool.destroy();
        Ok(buffer)
    }
}

impl Drop for DragIcon {
    fn drop(&mut self) {
        if let Some(viewport) = self.viewport.take() {
            viewport.destroy();
        }
        self.surface.destroy();
        if let Some(buffer) = self.buffer.take() {
            buffer.destroy();
        }
    }
}

fn create_memory_file() -> anyhow::Result<File> {
    // SAFETY: The name is a valid C string, and the descriptor is checked before it is owned.
    let fd = unsafe { libc::memfd_create(c"gpui-drag-icon".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("failed to create a memory file");
    }
    // SAFETY: `memfd_create` returned this descriptor, and nothing else owns it.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::px;
    use std::io::{Read as _, Seek as _};

    fn layout(x: f32, y: f32, width: f32, height: f32, scale: f32) -> Option<DragIconLayout> {
        DragIconLayout::new(
            Bounds::new(point(px(x), px(y)), size(px(width), px(height))),
            scale,
        )
    }

    #[test]
    fn an_icon_at_a_whole_scale_has_the_size_of_the_view() {
        let layout = layout(-34.4, -20., 100.2, 30., 2.).expect("an icon");
        assert_eq!(layout.offset, point(-34, -20));
        assert_eq!(layout.size, size(101, 30));
        assert_eq!(
            layout.buffer_size,
            size(DevicePixels(202), DevicePixels(60))
        );
    }

    #[test]
    fn an_icon_at_a_fractional_scale_grows_to_whole_device_pixels() {
        for scale in [1.25, 1.5, 1.75, 1.2] {
            for length in 1..200 {
                let layout = layout(0., 0., length as f32, 30., scale).expect("an icon");
                let device_length = layout.size.width as f32 * scale;
                assert!(layout.size.width >= length);
                assert!((device_length - layout.buffer_size.width.0 as f32).abs() < 0.01);
            }
        }
    }

    #[test]
    fn a_view_without_a_size_has_no_icon() {
        assert_eq!(layout(0., 0., 0., 30., 1.), None);
        assert_eq!(layout(0., 0., 30., 0., 1.), None);
        assert_eq!(layout(0., 0., 30., f32::NAN, 1.), None);
        assert_eq!(layout(0., 0., 30., 30., 0.), None);
    }

    #[test]
    fn a_memory_file_holds_what_is_written() {
        let mut file = create_memory_file().expect("a memory file");
        file.write_all(&[1, 2, 3, 4]).expect("written");
        file.rewind().expect("rewound");
        let mut read = Vec::new();
        file.read_to_end(&mut read).expect("read");
        assert_eq!(read, [1, 2, 3, 4]);
    }
}
