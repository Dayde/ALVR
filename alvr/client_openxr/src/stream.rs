use crate::{
    graphics::{self, ProjectionLayerAlphaConfig, ProjectionLayerBuilder},
    interaction::{self, InteractionContext, InteractionSourcesConfig},
};
use alvr_client_core::{
    ClientCoreContext, VideoFrameMetadata,
    video_decoder::{self, VideoDecoderConfig, VideoDecoderSource},
};
use alvr_common::{
    AlvrFoveatedEncodingParams, DETACHED_CONTROLLER_LEFT_ID, DETACHED_CONTROLLER_RIGHT_ID,
    HAND_LEFT_ID, HAND_RIGHT_ID, HEAD_ID, Pose, RelaxedAtomic, ViewParams,
    anyhow::Result,
    error,
    glam::{UVec2, Vec2},
    info,
    parking_lot::RwLock,
    warn,
};
use alvr_graphics::{GraphicsContext, StreamRenderer, StreamViewParams};
use alvr_packets::{ClientStreamConfig, RealTimeConfig, TrackingData};
use alvr_session::{
    ClientsideFoveationConfig, ClientsideFoveationMode, ClientsidePostProcessingConfig, CodecType,
    MediacodecProperty, PassthroughMode, UpscalingConfig,
};
use alvr_system_info::Platform;
use openxr as xr;
use std::{
    ptr,
    rc::Rc,
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const DECODER_MAX_TIMEOUT_MULTIPLIER: f32 = 0.8;
// Furthest a frame's display time may be after the predicted vsync time
const MAX_DISPLAY_TIME_AHEAD: Duration = Duration::from_millis(100);

pub struct ParsedStreamConfig {
    pub view_resolution: UVec2,
    pub refresh_rate_hint: f32,
    pub encoding_gamma: f32,
    pub enable_hdr: bool,
    pub passthrough: Option<PassthroughMode>,
    pub foveated_encoding_config: Option<AlvrFoveatedEncodingParams>,
    pub clientside_foveation_config: Option<ClientsideFoveationConfig>,
    pub clientside_post_processing: Option<ClientsidePostProcessingConfig>,
    pub upscaling: Option<UpscalingConfig>,
    pub force_software_decoder: bool,
    pub max_buffering_frames: f32,
    pub buffering_history_weight: f32,
    pub decoder_options: Vec<(String, MediacodecProperty)>,
    pub interaction_sources: InteractionSourcesConfig,
}

impl ParsedStreamConfig {
    pub fn new(config: &ClientStreamConfig) -> Self {
        Self {
            view_resolution: config.negotiated_config.view_resolution,
            refresh_rate_hint: config.negotiated_config.refresh_rate_hint,
            encoding_gamma: config.negotiated_config.encoding_gamma,
            enable_hdr: config.negotiated_config.enable_hdr,
            passthrough: config.settings.video.passthrough.as_option().cloned(),
            foveated_encoding_config: config.negotiated_config.foveated_encoding,
            clientside_foveation_config: config
                .settings
                .video
                .clientside_foveation
                .as_option()
                .cloned(),
            clientside_post_processing: config
                .settings
                .video
                .clientside_post_processing
                .as_option()
                .cloned(),
            upscaling: config.settings.video.upscaling.as_option().cloned(),
            force_software_decoder: config.settings.video.force_software_decoder,
            max_buffering_frames: config.settings.video.max_buffering_frames,
            buffering_history_weight: config.settings.video.buffering_history_weight,
            decoder_options: config.settings.video.mediacodec_extra_options.clone(),
            interaction_sources: InteractionSourcesConfig::new(config),
        }
    }
}

pub struct StreamContext {
    core_context: Arc<ClientCoreContext>,
    xr_session: xr::Session<xr::OpenGlEs>,
    interaction_context: Arc<RwLock<InteractionContext>>,
    stage_reference_space: Arc<xr::Space>,
    view_reference_space: Arc<xr::Space>,
    swapchains: [xr::Swapchain<xr::OpenGlEs>; 2],
    last_good_video_frame_metadata: VideoFrameMetadata,
    input_thread: Option<JoinHandle<()>>,
    input_thread_running: Arc<RelaxedAtomic>,
    config: ParsedStreamConfig,
    target_view_resolution: UVec2,
    renderer: StreamRenderer,
    decoder: Option<(VideoDecoderConfig, VideoDecoderSource)>,
    use_custom_reprojection: bool,
    display_times_ahead_count: u64,
    diagnostics: FrameDiagnostics,
    // b3w1 diagnostics: how long the last render() waited for the decoder, and if it got a frame
    pub(crate) last_decoder_wait: Duration,
    pub(crate) last_got_frame: bool,
}

// b3w1 diagnostics: when new video frames arrive, printed to stderr (the client log) every 5 s.
// eprintln because info! is filtered out by the streamer's log settings once connected.
struct FrameDiagnostics {
    period_start: Instant,
    new_frames: u32,
    repeated_frames: u32,
    last_new_frame: Option<Instant>,
    max_gap: Duration,
}

impl FrameDiagnostics {
    fn new() -> Self {
        Self {
            period_start: Instant::now(),
            new_frames: 0,
            repeated_frames: 0,
            last_new_frame: None,
            max_gap: Duration::ZERO,
        }
    }

    fn frame(&mut self, is_new: bool, timestamp: Duration) {
        let now = Instant::now();
        if is_new {
            self.new_frames += 1;
            if let Some(last) = self.last_new_frame {
                let gap = now - last;
                self.max_gap = self.max_gap.max(gap);
                if gap > Duration::from_millis(40) {
                    eprintln!(
                        "{} [b3w1 diag] no new video frame for {:.0} ms, then target {}",
                        utc_now(),
                        gap.as_secs_f64() * 1000.0,
                        timestamp.as_nanos()
                    );
                }
            }
            self.last_new_frame = Some(now);
        } else {
            self.repeated_frames += 1;
        }

        let elapsed = now - self.period_start;
        if elapsed >= Duration::from_secs(5) {
            eprintln!(
                "{} [b3w1 diag] {:.1} s: {} new frames, {} repeated frames, longest gap {:.1} ms",
                utc_now(),
                elapsed.as_secs_f64(),
                self.new_frames,
                self.repeated_frames,
                self.max_gap.as_secs_f64() * 1000.0
            );
            self.period_start = now;
            self.new_frames = 0;
            self.repeated_frames = 0;
            self.max_gap = Duration::ZERO;
        }
    }
}

// b3w1 diagnostics: timing of each OpenXR frame of the stream, to see when the client misses
// Monado's display slots. A frame is logged when it skips a display period or reaches
// xrEndFrame less than 2 ms before its display time; a summary is printed every 5 s.
pub(crate) struct LoopDiagnostics {
    period_start: Instant,
    last_display_time_ns: Option<i64>,
    lines: u32,
    frames: u32,
    skipped_periods: u64,
    late_submits: u32,
    max_wait_frame: Duration,
    max_decoder_wait: Duration,
    max_render: Duration,
    max_begin: Duration,
    max_end: Duration,
    max_display_offset_ns: i64,
    min_display_offset_ns: i64,
    min_margin_ns: i64,
}

impl LoopDiagnostics {
    const MAX_LINES: u32 = 30;

    pub(crate) fn new() -> Self {
        Self {
            period_start: Instant::now(),
            last_display_time_ns: None,
            lines: 0,
            frames: 0,
            skipped_periods: 0,
            late_submits: 0,
            max_wait_frame: Duration::ZERO,
            max_decoder_wait: Duration::ZERO,
            max_render: Duration::ZERO,
            max_begin: Duration::ZERO,
            max_end: Duration::ZERO,
            max_display_offset_ns: i64::MIN,
            min_display_offset_ns: i64::MAX,
            min_margin_ns: i64::MAX,
        }
    }

    /// `margin_ns` is the predicted display time minus the runtime's clock right after
    /// xrEndFrame: negative means the frame was submitted after it should have been shown.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn frame(
        &mut self,
        display_time_ns: i64,
        display_period_ns: i64,
        wait_frame: Duration,
        decoder_wait: Duration,
        got_frame: bool,
        render: Duration,
        begin: Duration,
        end: Duration,
        display_offset_ns: i64,
        margin_ns: Option<i64>,
    ) {
        self.frames += 1;
        self.max_begin = self.max_begin.max(begin);
        self.max_end = self.max_end.max(end);
        self.max_display_offset_ns = self.max_display_offset_ns.max(display_offset_ns);
        self.min_display_offset_ns = self.min_display_offset_ns.min(display_offset_ns);
        let skipped = match self.last_display_time_ns {
            Some(last) if display_period_ns > 0 => {
                let periods = ((display_time_ns - last) as f64 / display_period_ns as f64).round();
                (periods as i64 - 1).max(0) as u64
            }
            _ => 0,
        };
        self.last_display_time_ns = Some(display_time_ns);
        self.skipped_periods += skipped;
        self.max_wait_frame = self.max_wait_frame.max(wait_frame);
        self.max_decoder_wait = self.max_decoder_wait.max(decoder_wait);
        self.max_render = self.max_render.max(render);
        let late = margin_ns.is_some_and(|m| m < 0);
        if late {
            self.late_submits += 1;
        }
        if let Some(m) = margin_ns {
            self.min_margin_ns = self.min_margin_ns.min(m);
        }

        let tight = margin_ns.is_some_and(|m| m < 2_000_000);
        if (skipped > 0 || tight) && self.lines < Self::MAX_LINES {
            self.lines += 1;
            eprintln!(
                "{} [b3w1 diag] frame: {} display periods skipped, wait_frame {:.1} ms, begin \
                 {:.1} ms, decoder wait {:.1} ms ({}), render {:.1} ms, end {:.1} ms, layer time \
                 {:+.1} ms from vsync, submitted {} before display time {}",
                utc_now(),
                skipped,
                wait_frame.as_secs_f64() * 1000.0,
                begin.as_secs_f64() * 1000.0,
                decoder_wait.as_secs_f64() * 1000.0,
                if got_frame {
                    "new frame"
                } else {
                    "no frame, repeat"
                },
                render.as_secs_f64() * 1000.0,
                end.as_secs_f64() * 1000.0,
                display_offset_ns as f64 / 1e6,
                margin_ns.map_or("?".to_string(), |m| format!("{:.1} ms", m as f64 / 1e6)),
                display_time_ns
            );
        }

        let elapsed = self.period_start.elapsed();
        if elapsed >= Duration::from_secs(5) {
            eprintln!(
                "{} [b3w1 diag] {:.1} s: {} OpenXR frames, {} display periods skipped, {} \
                 submitted after their display time, max wait_frame {:.1} ms, max decoder wait \
                 {:.1} ms, max render {:.1} ms, max begin {:.1} ms, max end {:.1} ms, layer time \
                 {:+.1}..{:+.1} ms from vsync, smallest margin {}",
                utc_now(),
                elapsed.as_secs_f64(),
                self.frames,
                self.skipped_periods,
                self.late_submits,
                self.max_wait_frame.as_secs_f64() * 1000.0,
                self.max_decoder_wait.as_secs_f64() * 1000.0,
                self.max_render.as_secs_f64() * 1000.0,
                self.max_begin.as_secs_f64() * 1000.0,
                self.max_end.as_secs_f64() * 1000.0,
                self.min_display_offset_ns as f64 / 1e6,
                self.max_display_offset_ns as f64 / 1e6,
                if self.min_margin_ns == i64::MAX {
                    "?".to_string()
                } else {
                    format!("{:.1} ms", self.min_margin_ns as f64 / 1e6)
                }
            );
            *self = Self {
                last_display_time_ns: self.last_display_time_ns,
                ..Self::new()
            };
        }
    }
}

// HH:MM:SS.mmm in UTC, like the timestamps of the other client log lines
pub(crate) fn utc_now() -> String {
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

impl StreamContext {
    pub fn new(
        core_ctx: Arc<ClientCoreContext>,
        xr_session: xr::Session<xr::OpenGlEs>,
        gfx_ctx: Rc<GraphicsContext>,
        interaction_ctx: Arc<RwLock<InteractionContext>>,
        config: ParsedStreamConfig,
    ) -> StreamContext {
        interaction_ctx
            .write()
            .select_sources(&config.interaction_sources);

        let xr_exts = xr_session.instance().exts();

        if xr_exts.fb_display_refresh_rate.is_some() {
            xr_session
                .request_display_refresh_rate(config.refresh_rate_hint)
                .unwrap();
        }

        let foveation_profile = if let Some(config) = &config.clientside_foveation_config
            && xr_exts.fb_swapchain_update_state.is_some()
            && xr_exts.fb_foveation.is_some()
            && xr_exts.fb_foveation_configuration.is_some()
        {
            let level;
            let dynamic;
            match config.mode {
                ClientsideFoveationMode::Static { level: lvl } => {
                    level = lvl;
                    dynamic = false;
                }
                ClientsideFoveationMode::Dynamic { max_level } => {
                    level = max_level;
                    dynamic = true;
                }
            };

            xr_session
                .create_foveation_profile(Some(xr::FoveationLevelProfile {
                    level: xr::FoveationLevelFB::from_raw(level as i32),
                    vertical_offset: config.vertical_offset_deg,
                    dynamic: xr::FoveationDynamicFB::from_raw(dynamic as i32),
                }))
                .ok()
        } else {
            None
        };

        let target_view_resolution = alvr_graphics::compute_target_view_resolution(
            config.view_resolution,
            &config.upscaling,
        );
        let format = graphics::swapchain_format(&gfx_ctx, &xr_session, config.enable_hdr);

        let swapchains = [
            graphics::create_swapchain(
                &xr_session,
                &gfx_ctx,
                target_view_resolution,
                format,
                foveation_profile.as_ref(),
            ),
            graphics::create_swapchain(
                &xr_session,
                &gfx_ctx,
                target_view_resolution,
                format,
                foveation_profile.as_ref(),
            ),
        ];

        let renderer = StreamRenderer::new(
            gfx_ctx,
            config.view_resolution,
            target_view_resolution,
            [
                swapchains[0]
                    .enumerate_images()
                    .unwrap()
                    .iter()
                    .map(|i| *i as _)
                    .collect(),
                swapchains[1]
                    .enumerate_images()
                    .unwrap()
                    .iter()
                    .map(|i| *i as _)
                    .collect(),
            ],
            format,
            config.foveated_encoding_config,
            !((core_ctx.platform().is_pico()
                || (core_ctx.platform() == Platform::SamsungGalaxyXR))
                && config.enable_hdr),
            // TODO: Find a driver heuristic for the limited range bug instead?
            core_ctx.platform() != Platform::SamsungGalaxyXR && !config.enable_hdr,
            config.encoding_gamma,
            config.upscaling.clone(),
        );

        {
            let int_ctx = interaction_ctx.read();
            core_ctx.send_active_interaction_profile(
                *HAND_LEFT_ID,
                int_ctx.hands_interaction[0].controllers_profile_id,
                int_ctx.hands_interaction[0].input_ids.clone(),
            );
            core_ctx.send_active_interaction_profile(
                *HAND_RIGHT_ID,
                int_ctx.hands_interaction[1].controllers_profile_id,
                int_ctx.hands_interaction[1].input_ids.clone(),
            );
        }

        let input_thread_running = Arc::new(RelaxedAtomic::new(false));

        let stage_reference_space = Arc::new(interaction::get_reference_space(
            &xr_session,
            xr::ReferenceSpaceType::STAGE,
        ));
        let view_reference_space = Arc::new(interaction::get_reference_space(
            &xr_session,
            xr::ReferenceSpaceType::VIEW,
        ));

        let mut this = StreamContext {
            use_custom_reprojection: core_ctx.platform().is_yvr(),
            core_context: core_ctx,
            xr_session,
            interaction_context: interaction_ctx,
            stage_reference_space,
            view_reference_space,
            swapchains,
            last_good_video_frame_metadata: VideoFrameMetadata {
                view_params: [ViewParams::DUMMY; 2],
                foveation_center_shifts: None,
            },
            input_thread: None,
            input_thread_running,
            config,
            target_view_resolution,
            renderer,
            decoder: None,
            display_times_ahead_count: 0,
            diagnostics: FrameDiagnostics::new(),
            last_decoder_wait: Duration::ZERO,
            last_got_frame: false,
        };

        this.update_reference_space();

        this
    }

    pub fn uses_passthrough(&self) -> bool {
        self.config.passthrough.is_some()
    }

    pub fn update_reference_space(&mut self) {
        self.input_thread_running.set(false);

        self.stage_reference_space = Arc::new(interaction::get_reference_space(
            &self.xr_session,
            xr::ReferenceSpaceType::STAGE,
        ));
        self.view_reference_space = Arc::new(interaction::get_reference_space(
            &self.xr_session,
            xr::ReferenceSpaceType::VIEW,
        ));

        self.core_context.send_playspace(
            self.xr_session
                .reference_space_bounds_rect(xr::ReferenceSpaceType::STAGE)
                .unwrap()
                .map(|a| Vec2::new(a.width, a.height)),
        );

        if let Some(running) = self.input_thread.take() {
            running.join().ok();
        }

        self.input_thread_running.set(true);

        self.input_thread = Some(thread::spawn({
            let core_ctx = Arc::clone(&self.core_context);
            let xr_session = self.xr_session.clone();
            let interaction_ctx = Arc::clone(&self.interaction_context);
            let stage_reference_space = Arc::clone(&self.stage_reference_space);
            let view_reference_space = Arc::clone(&self.view_reference_space);
            let refresh_rate = self.config.refresh_rate_hint;
            let running = Arc::clone(&self.input_thread_running);
            move || {
                stream_input_loop(
                    &core_ctx,
                    xr_session,
                    &interaction_ctx,
                    &stage_reference_space,
                    &view_reference_space,
                    refresh_rate,
                    running,
                )
            }
        }));
    }

    pub fn maybe_initialize_decoder(&mut self, codec: CodecType, config_nal: Vec<u8>) {
        let new_config = VideoDecoderConfig {
            codec,
            force_software_decoder: self.config.force_software_decoder,
            max_buffering_frames: self.config.max_buffering_frames,
            buffering_history_weight: self.config.buffering_history_weight,
            options: self.config.decoder_options.clone(),
            config_buffer: config_nal,
        };

        let maybe_config = if let Some((config, _)) = &self.decoder {
            (new_config != *config).then_some(new_config)
        } else {
            Some(new_config)
        };

        if let Some(config) = maybe_config {
            let (mut sink, source) = video_decoder::create_decoder(config.clone(), {
                let ctx = Arc::clone(&self.core_context);
                move |maybe_timestamp: Result<Duration>| match maybe_timestamp {
                    Ok(timestamp) => ctx.report_frame_decoded(timestamp),
                    Err(e) => ctx.report_fatal_decoder_error(&e.to_string()),
                }
            });
            self.decoder = Some((config, source));

            self.core_context.set_decoder_input_callback(Box::new(
                move |timestamp, buffer| -> bool { sink.push_nal(timestamp, buffer) },
            ));
        }
    }

    pub fn update_real_time_config(&mut self, config: &RealTimeConfig) {
        self.config.passthrough = config.passthrough.clone();
        self.config.clientside_post_processing = config.clientside_post_processing.clone();
    }

    pub fn render(
        &mut self,
        frame_interval: Duration,
        vsync_time: Duration,
    ) -> (ProjectionLayerBuilder<'_>, Duration) {
        let xr_vsync_time = xr::Time::from_nanos(vsync_time.as_nanos() as _);
        let frame_poll_deadline = Instant::now()
            + Duration::from_secs_f32(
                frame_interval.as_secs_f32() * DECODER_MAX_TIMEOUT_MULTIPLIER,
            );
        let mut frame_result = None;
        let decoder_wait_start = Instant::now();
        if let Some((_, source)) = &mut self.decoder {
            while frame_result.is_none() && Instant::now() < frame_poll_deadline {
                frame_result = source.get_frame();
                thread::sleep(Duration::from_micros(500));
            }
        }
        self.last_decoder_wait = decoder_wait_start.elapsed();
        self.last_got_frame = frame_result.is_some();

        let (timestamp, frame_metadata, buffer_ptr) =
            if let Some((timestamp, buffer_ptr)) = frame_result {
                if let Some(metadata) = self.core_context.report_compositor_start(timestamp) {
                    self.last_good_video_frame_metadata = VideoFrameMetadata {
                        foveation_center_shifts: metadata
                            .foveation_center_shifts
                            .or(self.last_good_video_frame_metadata.foveation_center_shifts),
                        ..metadata
                    };
                }

                // Keep displaying new images even when their metadata is unavailable.
                (timestamp, self.last_good_video_frame_metadata, buffer_ptr)
            } else {
                (
                    vsync_time,
                    self.last_good_video_frame_metadata,
                    ptr::null_mut(),
                )
            };
        let view_params = frame_metadata.view_params;
        self.diagnostics.frame(!buffer_ptr.is_null(), timestamp);

        let left_swapchain_idx = self.swapchains[0].acquire_image().unwrap();
        let right_swapchain_idx = self.swapchains[1].acquire_image().unwrap();

        self.swapchains[0]
            .wait_image(xr::Duration::INFINITE)
            .unwrap();
        self.swapchains[1]
            .wait_image(xr::Duration::INFINITE)
            .unwrap();

        let (flags, maybe_views) = self
            .xr_session
            .locate_views(
                xr::ViewConfigurationType::PRIMARY_STEREO,
                xr_vsync_time,
                &self.stage_reference_space,
            )
            .unwrap();

        let current_headset_views = if flags.contains(xr::ViewStateFlags::ORIENTATION_VALID) {
            maybe_views
        } else {
            vec![crate::default_view(), crate::default_view()]
        };

        // The poses and FoVs we received from the PC runtime, which may differ and/or include
        // altered FoVs based on settings and view conversions done for canting.
        let input_view_params = view_params;
        let mut output_view_params = input_view_params;
        // Avoid passing invalid timestamp to runtime.
        // `timestamp` is generally a current vsync time, but may be repeated if frames are
        // dropped. Some runtimes dislike it if the timestamp is repeated for too long, so after
        // one second we begin presenting a lagged vsync time instead.
        let mut openxr_display_time =
            Duration::max(timestamp, vsync_time.saturating_sub(Duration::from_secs(1)));

        // A valid timestamp lands near the vsync it is shown at. One far in the future (e.g. a
        // stale stamp from a previous session) can make some runtimes block in xrEndFrame.
        if openxr_display_time > vsync_time + MAX_DISPLAY_TIME_AHEAD {
            if self.display_times_ahead_count == 0 {
                warn!(
                    "Frame timestamp is {:.1} ms after the predicted display time, using the \
                    predicted display time instead",
                    (openxr_display_time - vsync_time).as_secs_f64() * 1000.0
                );
            }
            self.display_times_ahead_count += 1;

            openxr_display_time = vsync_time;
        }

        // b3w1 experiment: Monado keeps a layer whose display time is ahead of its next vsync and
        // blocks the next xrBeginFrame until then. B3W1_LAYER_AT_VSYNC=1 submits every layer for
        // the predicted display time instead.
        static LAYER_AT_VSYNC: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| std::env::var_os("B3W1_LAYER_AT_VSYNC").is_some());
        if *LAYER_AT_VSYNC {
            openxr_display_time = vsync_time;
        }

        // (shinyquagsire23) I don't entirely trust runtimes to implement CompositionLayerProjectionView
        // correctly, but if we do trust them, avoid doing rotation ourselves. Otherwise, rerender.
        // Ex: YVR/PFDMR has issues with aspect ratio mismatches and passthrough compositing.
        if self.use_custom_reprojection {
            output_view_params = [
                ViewParams {
                    pose: crate::from_xr_pose(current_headset_views[0].pose),
                    fov: crate::from_xr_fov(current_headset_views[0].fov),
                },
                ViewParams {
                    pose: crate::from_xr_pose(current_headset_views[1].pose),
                    fov: crate::from_xr_fov(current_headset_views[1].fov),
                },
            ];

            openxr_display_time = vsync_time;
        }

        self.renderer.set_probe_target(timestamp.as_nanos() as u64);
        self.renderer.render(
            buffer_ptr,
            [
                StreamViewParams {
                    swapchain_index: left_swapchain_idx,
                    input_view_params: input_view_params[0],
                    output_view_params: output_view_params[0],
                },
                StreamViewParams {
                    swapchain_index: right_swapchain_idx,
                    input_view_params: input_view_params[1],
                    output_view_params: output_view_params[1],
                },
            ],
            self.config.passthrough.as_ref(),
            frame_metadata
                .foveation_center_shifts
                .map(|centers| centers.map(Vec2::from_array)),
        );

        self.swapchains[0].release_image().unwrap();
        self.swapchains[1].release_image().unwrap();

        if !buffer_ptr.is_null()
            && let Some(xr_now) = crate::xr_runtime_now(self.xr_session.instance())
        {
            self.core_context.report_submit(
                timestamp,
                vsync_time.saturating_sub(Duration::from_nanos(xr_now.as_nanos() as u64)),
            );
        }

        let rect = xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: self.target_view_resolution.x as _,
                height: self.target_view_resolution.y as _,
            },
        };

        let clientside_post_processing = self
            .xr_session
            .instance()
            .exts()
            .fb_composition_layer_settings
            .and(self.config.clientside_post_processing.clone());

        let layer = ProjectionLayerBuilder::new(
            &self.stage_reference_space,
            [
                xr::CompositionLayerProjectionView::new()
                    .pose(crate::to_xr_pose(output_view_params[0].pose))
                    .fov(crate::to_xr_fov(output_view_params[0].fov))
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[0])
                            .image_array_index(0)
                            .image_rect(rect),
                    ),
                xr::CompositionLayerProjectionView::new()
                    .pose(crate::to_xr_pose(output_view_params[1].pose))
                    .fov(crate::to_xr_fov(output_view_params[1].fov))
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[1])
                            .image_array_index(0)
                            .image_rect(rect),
                    ),
            ],
            self.config
                .passthrough
                .clone()
                .map(|mode| ProjectionLayerAlphaConfig {
                    premultiplied: matches!(
                        mode,
                        PassthroughMode::Blend {
                            premultiplied_alpha: true,
                            ..
                        } | PassthroughMode::RgbChromaKey(_)
                            | PassthroughMode::HsvChromaKey(_)
                    ),
                }),
            clientside_post_processing,
        );

        (layer, openxr_display_time)
    }
}

impl Drop for StreamContext {
    fn drop(&mut self) {
        self.input_thread_running.set(false);
        self.input_thread.take().unwrap().join().ok();

        if self.display_times_ahead_count > 0 {
            info!(
                "{} frames had a timestamp too far in the future and were shown at the predicted \
                display time",
                self.display_times_ahead_count
            );
        }
    }
}

fn stream_input_loop(
    core_ctx: &ClientCoreContext,
    xr_session: xr::Session<xr::OpenGlEs>,
    interaction_ctx: &RwLock<InteractionContext>,
    stage_reference_space: &xr::Space,
    view_reference_space: &xr::Space,
    refresh_rate: f32,
    running: Arc<RelaxedAtomic>,
) {
    let mut last_controller_poses = [Pose::IDENTITY; 2];
    let mut last_palm_poses = [Pose::IDENTITY; 2];
    let mut last_view_params = [ViewParams::DUMMY; 2];

    let mut deadline = Instant::now();
    let frame_interval = Duration::from_secs_f32(1.0 / refresh_rate);
    while running.value() {
        let int_ctx_lock = interaction_ctx.read();
        let int_ctx = &*int_ctx_lock;
        // Streaming related inputs are updated here. Make sure every input poll is done in this
        // thread
        if let Err(e) = xr_session.sync_actions(&[(&int_ctx.action_set).into()]) {
            error!("{e}");
            return;
        }

        let Some(now) = crate::xr_runtime_now(xr_session.instance()).map(crate::from_xr_time)
        else {
            error!("Cannot poll tracking: invalid time");
            return;
        };

        let target_time = now + core_ctx.get_total_prediction_offset();

        let Some((head_motion, local_views)) = interaction::get_head_data(
            &xr_session,
            core_ctx.platform(),
            stage_reference_space,
            view_reference_space,
            now,
            target_time,
            &last_view_params,
        ) else {
            // The headset is not tracked. Stay paced, or every iteration missed meanwhile would
            // run back to back once tracking returns and flood the streamer with packets.
            deadline = Instant::now() + frame_interval / 3;
            thread::sleep(frame_interval / 3);
            continue;
        };

        if let Some(views) = local_views {
            core_ctx.send_view_params(views);
            last_view_params = views;
        }

        let mut device_motions = Vec::with_capacity(3);

        device_motions.push((*HEAD_ID, head_motion));

        let mut left_hand_data = crate::interaction::get_hand_data(
            &xr_session,
            core_ctx.platform(),
            stage_reference_space,
            now,
            target_time,
            &int_ctx.hands_interaction[0],
            &mut last_controller_poses[0],
            &mut last_palm_poses[0],
        );
        let mut right_hand_data = crate::interaction::get_hand_data(
            &xr_session,
            core_ctx.platform(),
            stage_reference_space,
            now,
            target_time,
            &int_ctx.hands_interaction[1],
            &mut last_controller_poses[1],
            &mut last_palm_poses[1],
        );

        // Monado reports a hand skeleton derived from the Index controllers ("conforming" hand
        // tracking) whenever they are tracked, which would hide the controllers below. On desktop
        // a tracked controller wins, the streamer derives the finger poses from its buttons.
        if core_ctx.platform() == Platform::LinuxPc {
            for hand_data in [&mut left_hand_data, &mut right_hand_data] {
                if hand_data.grip_motion.is_some() {
                    hand_data.skeleton_joints = None;
                }
            }
        }

        // Note: When multimodal input is enabled, we are sure that when free hands are used
        // (not holding controllers) the controller data is None.
        if (int_ctx.multimodal_hands_enabled || left_hand_data.skeleton_joints.is_none())
            && let Some(motion) = left_hand_data.grip_motion
        {
            device_motions.push((*HAND_LEFT_ID, motion));
        }
        if (int_ctx.multimodal_hands_enabled || right_hand_data.skeleton_joints.is_none())
            && let Some(motion) = right_hand_data.grip_motion
        {
            device_motions.push((*HAND_RIGHT_ID, motion));
        }

        if int_ctx.multimodal_hands_enabled
            && let Some(detached_controller) = left_hand_data.detached_grip_motion
        {
            device_motions.push((*DETACHED_CONTROLLER_LEFT_ID, detached_controller));
        }
        if int_ctx.multimodal_hands_enabled
            && let Some(detached_controller) = right_hand_data.detached_grip_motion
        {
            device_motions.push((*DETACHED_CONTROLLER_RIGHT_ID, detached_controller));
        }

        let face = interaction::get_face_data(
            &xr_session,
            core_ctx.platform(),
            &int_ctx.face_sources,
            stage_reference_space,
            view_reference_space,
            head_motion.pose.orientation,
            now,
        );

        let body = int_ctx
            .body_source
            .as_ref()
            .and_then(|source| interaction::get_body_skeleton(source, stage_reference_space, now));

        if let Some(source) = &int_ctx.body_source {
            device_motions.append(&mut interaction::get_bd_motion_trackers(source, now));
        }

        drop(int_ctx_lock);

        // Even though the server is already adding the motion-to-photon latency, here we use
        // target_time as the poll_timestamp to compensate for the fact that video frames are sent
        // with the poll timestamp instead of the vsync time. This is to ensure correctness when
        // submitting frames to OpenXR. This won't cause any desync with the server because no time
        // sync step is performed between client and server.
        core_ctx.send_tracking(TrackingData {
            poll_timestamp: target_time,
            device_motions,
            hand_skeletons: [
                left_hand_data.skeleton_joints,
                right_hand_data.skeleton_joints,
            ],
            face,
            body,
        });

        let button_entries =
            interaction::update_buttons(&xr_session, &interaction_ctx.read().button_actions);
        if !button_entries.is_empty() {
            core_ctx.send_buttons(button_entries);
        }

        // Do not catch up on iterations missed during a stall: that would send a burst.
        deadline = Instant::max(deadline + frame_interval / 3, Instant::now());
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
    }
}
