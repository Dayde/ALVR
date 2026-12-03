// b3w1 diagnostics: finds frames that turn partly black on the headset side. Each eye of a GL
// texture is scaled down to 64 x 64 points with a nearest-neighbour blit, read back through a
// ring of pixel buffers a few frames later so the GPU never stalls, and grouped into an 8 x 8
// grid of cells. A frame where two or more cells go from lit to black is printed to stderr (the
// client log) with a map of the grid, like the streamer's probe of its encoder input.

use crate::{GraphicsContext, ck};
use glow::{self as gl, HasContext};
use std::{num::NonZeroU32, rc::Rc, time::Instant};

const POINTS: i32 = 64;
const GRID: usize = 8;
const CELLS: usize = GRID * GRID;
const SLOTS: usize = 4;
const EYE_BYTES: i32 = POINTS * POINTS * 4;
const BLACK: f32 = 0.01;
const LIT: f32 = 0.05;
const MAX_LINES: u32 = 20; // per 5 s, so a dark scene cannot flood the log

struct Slot {
    fence: Option<gl::NativeFence>,
    target: u64,
}

pub struct GridProbe {
    context: Rc<GraphicsContext>,
    name: &'static str,
    read_framebuffer: gl::NativeFramebuffer,
    small_textures: [gl::NativeTexture; 2],
    small_framebuffers: [gl::NativeFramebuffer; 2],
    buffers: [gl::NativeBuffer; SLOTS],
    slots: [Slot; SLOTS],
    next: usize,
    last_cells: [[f32; CELLS]; 2],
    // Mean of each sampled row, top first, to catch thin full-width bands that cells average out
    last_rows: [[f32; POINTS as usize]; 2],
    band_frames: [u32; 2],
    have_last: bool,
    // per 5 s report
    period_start: Instant,
    frames: u32,
    turned_black_frames: [u32; 2],
    readback_misses: u32,
    min_mean: [f32; 2],
    lines: u32,
}

impl GridProbe {
    /// `srgb`: the sampled textures are sRGB, so the small copies are too and keep the encoded
    /// values instead of converting them to linear
    pub fn new(context: Rc<GraphicsContext>, name: &'static str, srgb: bool) -> Self {
        let gl = &context.gl_context;
        context.make_current();

        unsafe {
            let read_framebuffer = ck!(gl.create_framebuffer().unwrap());
            let mut small_textures = vec![];
            let mut small_framebuffers = vec![];
            for _ in 0..2 {
                let texture = ck!(gl.create_texture().unwrap());
                ck!(gl.bind_texture(gl::TEXTURE_2D, Some(texture)));
                ck!(gl.tex_storage_2d(
                    gl::TEXTURE_2D,
                    1,
                    if srgb { gl::SRGB8_ALPHA8 } else { gl::RGBA8 },
                    POINTS,
                    POINTS
                ));
                let framebuffer = ck!(gl.create_framebuffer().unwrap());
                ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(framebuffer)));
                ck!(gl.framebuffer_texture_2d(
                    gl::DRAW_FRAMEBUFFER,
                    gl::COLOR_ATTACHMENT0,
                    gl::TEXTURE_2D,
                    Some(texture),
                    0,
                ));
                small_textures.push(texture);
                small_framebuffers.push(framebuffer);
            }
            ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, None));
            ck!(gl.bind_texture(gl::TEXTURE_2D, None));

            let buffers: Vec<_> = (0..SLOTS)
                .map(|_| {
                    let buffer = ck!(gl.create_buffer().unwrap());
                    ck!(gl.bind_buffer(gl::PIXEL_PACK_BUFFER, Some(buffer)));
                    ck!(gl.buffer_data_size(gl::PIXEL_PACK_BUFFER, 2 * EYE_BYTES, gl::STREAM_READ));
                    buffer
                })
                .collect();
            ck!(gl.bind_buffer(gl::PIXEL_PACK_BUFFER, None));

            Self {
                context: Rc::clone(&context),
                name,
                read_framebuffer,
                small_textures: small_textures.try_into().unwrap(),
                small_framebuffers: small_framebuffers.try_into().unwrap(),
                buffers: buffers.try_into().unwrap(),
                slots: std::array::from_fn(|_| Slot {
                    fence: None,
                    target: 0,
                }),
                next: 0,
                last_cells: [[0.0; CELLS]; 2],
                last_rows: [[0.0; POINTS as usize]; 2],
                band_frames: [0; 2],
                have_last: false,
                period_start: Instant::now(),
                frames: 0,
                turned_black_frames: [0; 2],
                readback_misses: 0,
                min_mean: [2.0; 2],
                lines: 0,
            }
        }
    }

    /// Samples both eyes. `textures` are GL_TEXTURE_2D names of `size` pixels; `target` is the
    /// frame's timestamp in nanoseconds, printed so lines can be matched with the streamer's.
    pub fn sample(&mut self, textures: [u32; 2], size: (i32, i32), target: u64) {
        let Some(textures) = textures
            .iter()
            .map(|t| NonZeroU32::new(*t).map(gl::NativeTexture))
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        // A clone, so `self` stays free for read() while the context is in use
        let context = Rc::clone(&self.context);
        let gl = &context.gl_context;
        context.make_current();

        unsafe {
            // Read the oldest sample (SLOTS frames ago) before reusing its slot
            if let Some(fence) = self.slots[self.next].fence.take() {
                let status = gl.client_wait_sync(fence, 0, 0);
                gl.delete_sync(fence);
                if status == gl::ALREADY_SIGNALED || status == gl::CONDITION_SATISFIED {
                    ck!(gl.bind_buffer(gl::PIXEL_PACK_BUFFER, Some(self.buffers[self.next])));
                    let ptr = gl.map_buffer_range(
                        gl::PIXEL_PACK_BUFFER,
                        0,
                        2 * EYE_BYTES,
                        gl::MAP_READ_BIT,
                    );
                    if !ptr.is_null() {
                        let data = std::slice::from_raw_parts(ptr, (2 * EYE_BYTES) as usize);
                        let target = self.slots[self.next].target;
                        self.read(data, target);
                        gl.unmap_buffer(gl::PIXEL_PACK_BUFFER);
                    } else {
                        self.readback_misses += 1;
                        self.have_last = false;
                    }
                    ck!(gl.bind_buffer(gl::PIXEL_PACK_BUFFER, None));
                } else {
                    self.readback_misses += 1;
                    // The next comparison would span two frames
                    self.have_last = false;
                }
            }

            ck!(gl.disable(gl::SCISSOR_TEST));
            for eye in 0..2 {
                ck!(gl.bind_framebuffer(gl::READ_FRAMEBUFFER, Some(self.read_framebuffer)));
                ck!(gl.framebuffer_texture_2d(
                    gl::READ_FRAMEBUFFER,
                    gl::COLOR_ATTACHMENT0,
                    gl::TEXTURE_2D,
                    Some(textures[eye]),
                    0,
                ));
                ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(self.small_framebuffers[eye])));
                ck!(gl.blit_framebuffer(
                    0,
                    0,
                    size.0,
                    size.1,
                    0,
                    0,
                    POINTS,
                    POINTS,
                    gl::COLOR_BUFFER_BIT,
                    gl::NEAREST,
                ));
                ck!(gl.bind_framebuffer(gl::READ_FRAMEBUFFER, Some(self.small_framebuffers[eye])));
                ck!(gl.bind_buffer(gl::PIXEL_PACK_BUFFER, Some(self.buffers[self.next])));
                ck!(gl.read_pixels(
                    0,
                    0,
                    POINTS,
                    POINTS,
                    gl::RGBA,
                    gl::UNSIGNED_BYTE,
                    gl::PixelPackData::BufferOffset((eye as i32 * EYE_BYTES) as u32),
                ));
            }
            ck!(gl.bind_buffer(gl::PIXEL_PACK_BUFFER, None));
            // Detach the source so a swapchain image is not kept bound here
            ck!(gl.bind_framebuffer(gl::READ_FRAMEBUFFER, Some(self.read_framebuffer)));
            ck!(gl.framebuffer_texture_2d(
                gl::READ_FRAMEBUFFER,
                gl::COLOR_ATTACHMENT0,
                gl::TEXTURE_2D,
                None,
                0,
            ));
            ck!(gl.bind_framebuffer(gl::FRAMEBUFFER, None));

            self.slots[self.next].fence = gl.fence_sync(gl::SYNC_GPU_COMMANDS_COMPLETE, 0).ok();
            self.slots[self.next].target = target;
            gl.flush();
        }
        self.next = (self.next + 1) % SLOTS;

        self.frames += 1;
        if self.period_start.elapsed().as_secs() >= 5 {
            eprintln!(
                "{} [b3w1 diag] {} grid: {} frames, frames with cells turning black: left {}, \
                 right {}; frames with full-width rows turning black: left {}, right {}; darkest \
                 grid mean {:.3} / {:.3}; readbacks missed {}",
                utc_now(),
                self.name,
                self.frames,
                self.turned_black_frames[0],
                self.turned_black_frames[1],
                self.band_frames[0],
                self.band_frames[1],
                self.min_mean[0],
                self.min_mean[1],
                self.readback_misses
            );
            self.period_start = Instant::now();
            self.frames = 0;
            self.turned_black_frames = [0; 2];
            self.band_frames = [0; 2];
            self.readback_misses = 0;
            self.min_mean = [2.0; 2];
            self.lines = 0;
        }
    }

    fn read(&mut self, data: &[u8], target: u64) {
        let mut cells = [[0.0f32; CELLS]; 2];
        let mut rows = [[0.0f32; POINTS as usize]; 2];
        let mut row_max = [[0.0f32; POINTS as usize]; 2];
        let per_cell = (POINTS as usize / GRID).pow(2) as f32;
        for (eye, eye_cells) in cells.iter_mut().enumerate() {
            let base = eye * EYE_BYTES as usize;
            for y in 0..POINTS as usize {
                let row = POINTS as usize - 1 - y;
                for x in 0..POINTS as usize {
                    let p = base + (y * POINTS as usize + x) * 4;
                    let value = (data[p] as f32 + data[p + 1] as f32 + data[p + 2] as f32) / 765.0;
                    rows[eye][row] += value / POINTS as f32;
                    row_max[eye][row] = row_max[eye][row].max(value);
                    // GL rows start at the bottom: row 0 of the map is the top of the image
                    let cell =
                        (GRID - 1 - y * GRID / POINTS as usize) * GRID + x * GRID / POINTS as usize;
                    eye_cells[cell] += value / per_cell;
                }
            }
        }

        for eye in 0..2 {
            let mean = cells[eye].iter().sum::<f32>() / CELLS as f32;
            self.min_mean[eye] = self.min_mean[eye].min(mean);
            let mut black = 0;
            let mut turned = 0;
            let mut map = String::with_capacity(CELLS + GRID);
            for (i, &value) in cells[eye].iter().enumerate() {
                if i > 0 && i % GRID == 0 {
                    map.push('/');
                }
                let was_lit = self.have_last && self.last_cells[eye][i] >= LIT;
                if value < BLACK {
                    black += 1;
                    if was_lit {
                        turned += 1;
                    }
                    map.push(if was_lit { 'X' } else { 'x' });
                } else {
                    map.push('.');
                }
            }
            // Two cells, so one dark object moving across a cell edge does not count
            if turned >= 2 {
                self.turned_black_frames[eye] += 1;
                if self.lines < MAX_LINES {
                    self.lines += 1;
                    let previous = self.last_cells[eye].iter().sum::<f32>() / CELLS as f32;
                    eprintln!(
                        "{} [b3w1 diag] {} {} eye: {turned} cells turned black, {black} of {CELLS} \
                         black, grid mean {mean:.3} (previous {previous:.3}), target {target}, \
                         grid {map}",
                        utc_now(),
                        self.name,
                        if eye == 0 { "left" } else { "right" },
                    );
                }
            }
        }
        // A whole sampled row going black from lit, like a tear or a missing slice
        for eye in 0..2 {
            let turned_rows: Vec<usize> = (0..POINTS as usize)
                .filter(|&r| {
                    self.have_last && self.last_rows[eye][r] >= LIT && row_max[eye][r] < BLACK
                })
                .collect();
            if !turned_rows.is_empty() {
                self.band_frames[eye] += 1;
                if self.lines < MAX_LINES {
                    self.lines += 1;
                    eprintln!(
                        "{} [b3w1 diag] {} {} eye: {} of {} sampled rows turned fully black \
                         (rows {:?}, row 0 at the top), target {target}",
                        utc_now(),
                        self.name,
                        if eye == 0 { "left" } else { "right" },
                        turned_rows.len(),
                        POINTS,
                        turned_rows,
                    );
                }
            }
        }

        self.last_cells = cells;
        self.last_rows = rows;
        self.have_last = true;
    }
}

impl Drop for GridProbe {
    fn drop(&mut self) {
        let gl = &self.context.gl_context;
        self.context.make_current();
        unsafe {
            for slot in &mut self.slots {
                if let Some(fence) = slot.fence.take() {
                    gl.delete_sync(fence);
                }
            }
            for buffer in self.buffers {
                gl.delete_buffer(buffer);
            }
            for framebuffer in self.small_framebuffers {
                gl.delete_framebuffer(framebuffer);
            }
            for texture in self.small_textures {
                gl.delete_texture(texture);
            }
            gl.delete_framebuffer(self.read_framebuffer);
        }
    }
}

// HH:MM:SS.mmm in UTC, like the timestamps of the other client log lines
fn utc_now() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let s = ms / 1000;
    format!(
        "{:02}:{:02}:{:02}.{:03}Z",
        (s / 3600) % 24,
        (s / 60) % 60,
        s % 60,
        ms % 1000
    )
}
