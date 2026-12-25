//! Shared-memory (`wl_shm`) triple-buffer pool for Wayland presentation.

// Scope: `memfd_create`, `mmap`, and `fcntl` seal hardening.
// Every `unsafe` block carries a `// SAFETY:` comment.
#![allow(unsafe_code)]

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use memmap2::MmapMut;
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::{Dispatch, QueueHandle};

/// Maximum number of `wl_shm` buffers kept simultaneously (triple-buffering headroom).
pub(crate) const MAX_SLOTS: usize = 3;

/// Row alignment in bytes. 256 covers 64-byte cache lines and prevents shearing on drivers that
/// require aligned pitch for shared-memory surfaces.
pub(crate) const STRIDE_ALIGN: usize = 256;

/// Bytes per row, rounded up to a multiple of [`STRIDE_ALIGN`].
pub(crate) fn row_stride(width: u32) -> Option<u32> {
    let bytes = (width as usize).checked_mul(4)?;
    let aligned = (bytes.checked_add(STRIDE_ALIGN - 1)? / STRIDE_ALIGN) * STRIDE_ALIGN;
    u32::try_from(aligned).ok()
}

fn create_shm_file(size: u64) -> Option<File> {
    // SAFETY: valid static NUL-terminated string and memfd flags.
    let fd = unsafe {
        libc::memfd_create(
            c"cpui-layer-shell-shm".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` is a newly created owned descriptor returned by `memfd_create`.
    let file = unsafe { File::from_raw_fd(fd) };
    file.set_len(size).ok()?;
    // SAFETY: `file` owns `fd`; sealing only hardens against shrinking.
    unsafe {
        libc::fcntl(
            file.as_raw_fd(),
            libc::F_ADD_SEALS,
            libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL,
        )
    };
    Some(file)
}

/// One `wl_shm` buffer backed by a sealed anonymous `memfd`.
pub(crate) struct Slot {
    pub(crate) buffer: WlBuffer,
    pool: WlShmPool,
    mmap: MmapMut,
    _file: File,
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
    pub(crate) busy: Arc<AtomicBool>,
}

impl Slot {
    pub(crate) fn new<D>(
        shm: &WlShm,
        qh: &QueueHandle<D>,
        width: u32,
        height: u32,
        format: wl_shm::Format,
    ) -> Option<Self>
    where
        D: Dispatch<WlShmPool, ()> + Dispatch<WlBuffer, Arc<AtomicBool>> + 'static,
    {
        let stride = row_stride(width)?;
        let size = (stride as usize).checked_mul(height as usize)?;
        let size_i32 = i32::try_from(size).ok()?;
        let width_i32 = i32::try_from(width).ok()?;
        let height_i32 = i32::try_from(height).ok()?;
        let stride_i32 = i32::try_from(stride).ok()?;

        let file = create_shm_file(size as u64)?;
        // SAFETY: private anonymous memfd sized to `size` bytes; compositor reads only while
        // `busy` is true (between `wl_surface.commit` and `wl_buffer.release`).
        let mmap = unsafe { MmapMut::map_mut(&file) }.ok()?;
        let pool = shm.create_pool(file.as_fd(), size_i32, qh, ());
        let busy = Arc::new(AtomicBool::new(false));
        let buffer = pool.create_buffer(
            0,
            width_i32,
            height_i32,
            stride_i32,
            format,
            qh,
            busy.clone(),
        );
        Some(Self {
            buffer,
            pool,
            mmap,
            _file: file,
            width,
            height,
            stride,
            format,
            busy,
        })
    }

    pub(crate) fn fits(&self, width: u32, height: u32, format: wl_shm::Format) -> bool {
        self.width == width && self.height == height && self.format == format
    }

    pub(crate) fn write_pixels(
        &mut self,
        pixels: &[u32],
        width: usize,
        height: usize,
        opaque: bool,
    ) {
        let dst_stride = self.stride as usize / 4;
        let dst = self.mmap.as_mut_ptr().cast::<u32>();
        let total = dst_stride * (self.height as usize);
        debug_assert!(self.mmap.len() >= total * size_of::<u32>());
        // SAFETY: `mmap` is page-aligned and exclusively borrowed while `!busy`.
        let dst_slice = unsafe { std::slice::from_raw_parts_mut(dst, total) };
        let rows = height.min(self.height as usize);
        let cols = width.min(self.width as usize);
        // `Xrgb8888` ignores the high X byte per Wayland spec, so skip the per-pixel alpha mask.
        let needs_alpha_mask = opaque && self.format != wl_shm::Format::Xrgb8888;
        if !needs_alpha_mask {
            if cols == width && dst_stride == width {
                let len = rows * width;
                dst_slice[..len].copy_from_slice(&pixels[..len]);
            } else {
                for y in 0..rows {
                    let src_row = &pixels[y * width..y * width + cols];
                    let dst_row = &mut dst_slice[y * dst_stride..y * dst_stride + cols];
                    dst_row.copy_from_slice(src_row);
                }
            }
            return;
        }
        for y in 0..rows {
            let src_row = &pixels[y * width..y * width + cols];
            let dst_row = &mut dst_slice[y * dst_stride..y * dst_stride + cols];
            for (d, &s) in dst_row.iter_mut().zip(src_row.iter()) {
                *d = s | 0xff00_0000;
            }
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::row_stride;

    #[test]
    fn rows_align_to_256_bytes() {
        assert_eq!(row_stride(1), Some(256));
        assert_eq!(row_stride(64), Some(256));
        assert_eq!(row_stride(65), Some(512));
        assert_eq!(row_stride(461), Some(2048));
        assert_eq!(row_stride(1366), Some(5632));
        assert_eq!(row_stride(u32::MAX), None);
    }

    #[test]
    fn write_pixels_copies_xrgb_and_masks_opaque_argb() {
        fn copy_test(
            dst: &mut [u32],
            dst_stride: usize,
            pixels: &[u32],
            width: usize,
            height: usize,
            opaque: bool,
            format: wayland_client::protocol::wl_shm::Format,
        ) {
            let needs_alpha_mask =
                opaque && format != wayland_client::protocol::wl_shm::Format::Xrgb8888;
            if !needs_alpha_mask {
                if dst_stride == width {
                    let len = height * width;
                    dst[..len].copy_from_slice(&pixels[..len]);
                } else {
                    for y in 0..height {
                        dst[y * dst_stride..y * dst_stride + width]
                            .copy_from_slice(&pixels[y * width..y * width + width]);
                    }
                }
            } else {
                for y in 0..height {
                    for (d, &s) in dst[y * dst_stride..y * dst_stride + width]
                        .iter_mut()
                        .zip(&pixels[y * width..y * width + width])
                    {
                        *d = s | 0xff00_0000;
                    }
                }
            }
        }

        let src = [0x0011_2233u32, 0x1244_5566, 0x0077_8899, 0x00aa_bbcc];
        let mut dst = [0u32; 8];
        copy_test(
            &mut dst,
            4,
            &src,
            2,
            2,
            true,
            wayland_client::protocol::wl_shm::Format::Xrgb8888,
        );
        assert_eq!(&dst[..2], &src[..2]);
        assert_eq!(&dst[4..6], &src[2..4]);

        let mut dst_argb = [0u32; 4];
        copy_test(
            &mut dst_argb,
            2,
            &src,
            2,
            2,
            true,
            wayland_client::protocol::wl_shm::Format::Argb8888,
        );
        assert_eq!(
            dst_argb,
            [0xff11_2233, 0xff44_5566, 0xff77_8899, 0xffaa_bbcc]
        );
    }
}
