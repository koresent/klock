use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    output::{OutputHandler, OutputState},
    reexports::calloop::{
        LoopHandle,
        timer::{TimeoutAction, Timer},
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers},
        pointer::{
            CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
        },
    },
    session_lock::{
        SessionLock, SessionLockHandler, SessionLockState, SessionLockSurface,
        SessionLockSurfaceConfigure,
    },
    shell::{
        WaylandSurface,
        xdg::{
            XdgShell,
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
        },
    },
    shm::{Shm, ShmHandler, slot::SlotPool},
};
use tiny_skia::PixmapMut;
use wayland_client::{
    Connection, Proxy, QueueHandle,
    globals::GlobalList,
    protocol::{wl_buffer, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
};
use zeroize::{Zeroize, Zeroizing};

use crate::auth::{AuthResponse, AuthState, AuthWorker};
use crate::config::Config;
use crate::media::{MediaCommand, MediaSnapshot, MediaWorker, PlaybackStatus};
use crate::render::animations::{CursorGlideState, FadeAnimation, ShakeAnimation, fade::FadePhase};
use crate::render::{
    CardUiState, MediaCardGeometry, MediaUiState, UiRenderer, compute_card_height,
    compute_input_row_geometry, compute_media_card_geometry, load_image, render_circular_avatar,
    render_rounded_artwork,
};

pub struct SurfaceView {
    pub surface: wl_surface::WlSurface,
    pub output: Option<wl_output::WlOutput>,
    pub _lock_surface: Option<SessionLockSurface>,
    pub window: Option<Window>,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
    pub has_drawn_visible: bool,
    pub frame_pending: bool,
    pub needs_redraw: bool,
    pub configured: bool,
    pub pool: SlotPool,
}

pub struct LockApp {
    pub conn: Connection,
    pub qh: QueueHandle<Self>,
    pub loop_handle: LoopHandle<'static, Self>,
    pub registry_state: RegistryState,
    pub compositor_state: CompositorState,
    pub output_state: OutputState,
    pub seat_state: SeatState,
    pub shm: Shm,

    pub session_lock_state: Option<SessionLockState>,
    pub session_lock: Option<SessionLock>,
    pub xdg_shell: Option<XdgShell>,

    pub keyboard: Option<wl_keyboard::WlKeyboard>,
    pub themed_pointer: Option<ThemedPointer>,
    pub cursor_pos: (f64, f64),
    pub current_cursor: CursorIcon,
    pub hover_peek: bool,
    pub hover_submit: bool,
    pub hover_media_prev: bool,
    pub hover_media_play: bool,
    pub hover_media_next: bool,
    pub input_focused: bool,
    pub surfaces: HashMap<u32, SurfaceView>,

    pub cfg: Config,
    pub ui: UiRenderer,
    pub auth_worker: AuthWorker,
    pub auth_state: AuthState,
    pub media_worker: Option<MediaWorker>,
    pub media: Option<MediaSnapshot>,

    pub display_name: String,
    pub password: Zeroizing<String>,
    pub reveal_password: bool,
    pub glide: CursorGlideState,
    pub shake: ShakeAnimation,
    pub fade: FadeAnimation,
    pub capslock: bool,

    pub is_windowed: bool,
    pub dev_escape: bool,
    pub target_monitor: Option<String>,
    pub exit: bool,
}

impl LockApp {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        conn: Connection,
        loop_handle: LoopHandle<'static, Self>,
        cfg: Config,
        is_windowed: bool,
        mock_pam: bool,
        dev_escape: bool,
        target_monitor: Option<String>,
        qh: &QueueHandle<Self>,
        globals: &GlobalList,
    ) -> Result<Self> {
        let registry_state = RegistryState::new(globals);
        let compositor_state =
            CompositorState::bind(globals, qh).context("Failed to bind wl_compositor")?;
        let output_state = OutputState::new(globals, qh);
        let seat_state = SeatState::new(globals, qh);
        let shm = Shm::bind(globals, qh).context("Failed to bind wl_shm")?;

        let (session_lock_state, xdg_shell) = if is_windowed {
            let xdg = XdgShell::bind(globals, qh).context("Failed to bind xdg_shell")?;
            (None, Some(xdg))
        } else {
            let lock = SessionLockState::new(globals, qh);
            (Some(lock), None)
        };

        let mut ui = UiRenderer::new().context("Failed to initialize UI renderer")?;

        if let Some(wall_path) = cfg.resolve_wallpaper()
            && let Ok(wall_img) = load_image(&wall_path)
        {
            ui.set_source_wallpaper(wall_img);
        }

        if cfg.card.show_avatar
            && let Some(avatar_path) = cfg.resolve_avatar()
            && let Ok(av_img) = load_image(&avatar_path)
        {
            let av_size = cfg.card.avatar_size as u32;
            let border_col = cfg
                .card
                .avatar_border_color
                .as_deref()
                .map(|c| crate::config::parse_color(c, 1.0));
            if let Ok(av_pix) =
                render_circular_avatar(&av_img, av_size, cfg.card.avatar_border_width, border_col)
            {
                ui.set_avatar(av_pix);
            }
        }

        let auth_worker = AuthWorker::spawn(mock_pam);
        let media_worker = if cfg.media.enabled {
            Some(MediaWorker::spawn(cfg.media.show_artwork))
        } else {
            None
        };
        let glide = CursorGlideState::new(cfg.input.cursor_glide.duration_ms);
        let display_name = cfg.user.resolve_display_name();

        Ok(Self {
            conn,
            qh: qh.clone(),
            loop_handle,
            registry_state,
            compositor_state,
            output_state,
            seat_state,
            shm,
            session_lock_state,
            session_lock: None,
            xdg_shell,
            keyboard: None,
            themed_pointer: None,
            cursor_pos: (0.0, 0.0),
            current_cursor: CursorIcon::Default,
            hover_peek: false,
            hover_submit: false,
            hover_media_prev: false,
            hover_media_play: false,
            hover_media_next: false,
            input_focused: true,
            surfaces: HashMap::new(),
            cfg,
            ui,
            auth_worker,
            auth_state: AuthState::Idle,
            media_worker,
            media: None,
            display_name,
            password: Zeroizing::new(String::new()),
            reveal_password: false,
            glide,
            shake: ShakeAnimation::new(),
            fade: FadeAnimation::new(true, 250),
            capslock: false,
            is_windowed,
            dev_escape,
            target_monitor,
            exit: false,
        })
    }

    pub fn start(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        if self.is_windowed {
            let xdg = self.xdg_shell.as_ref().unwrap();
            let surface = self.compositor_state.create_surface(qh);
            let window = xdg.create_window(surface.clone(), WindowDecorations::RequestServer, qh);
            window.set_title("klock preview");
            window.set_app_id("klock");
            window.set_min_size(Some((960, 540)));
            window.commit();

            let pool = SlotPool::new(1920 * 1080 * 4, &self.shm)?;
            let id = surface.id().protocol_id();
            self.surfaces.insert(
                id,
                SurfaceView {
                    surface,
                    output: None,
                    _lock_surface: None,
                    window: Some(window),
                    width: 0,
                    height: 0,
                    is_primary: true,
                    has_drawn_visible: false,
                    frame_pending: false,
                    needs_redraw: false,
                    configured: false,
                    pool,
                },
            );
        } else {
            let lock_state = self.session_lock_state.as_ref().unwrap();
            let lock = lock_state
                .lock(qh)
                .context("Compositor does not support ext-session-lock-v1")?;
            self.session_lock = Some(lock);

            let outputs: Vec<wl_output::WlOutput> = self.output_state.outputs().collect();
            for output in outputs {
                if let Some(info) = self.output_state.info(&output) {
                    if let Some((w, h)) = info.logical_size {
                        if w > 0 && h > 0 {
                            self.ui.warm_cache(&self.cfg, w as u32, h as u32);
                        }
                    } else if let Some(mode) = info.modes.iter().find(|m| m.current)
                        && mode.dimensions.0 > 0
                        && mode.dimensions.1 > 0
                    {
                        self.ui.warm_cache(
                            &self.cfg,
                            mode.dimensions.0 as u32,
                            mode.dimensions.1 as u32,
                        );
                    }
                }
                self.create_lock_surface_for_output(&output, qh)?;
            }
        }

        self.schedule_animation_timer();
        Ok(())
    }

    fn create_lock_surface_for_output(
        &mut self,
        output: &wl_output::WlOutput,
        qh: &QueueHandle<Self>,
    ) -> Result<()> {
        if self
            .surfaces
            .values()
            .any(|v| v.output.as_ref() == Some(output))
        {
            return Ok(());
        }

        let lock = match self.session_lock.as_ref() {
            Some(l) => l,
            None => return Ok(()),
        };

        let surface = self.compositor_state.create_surface(qh);
        let lock_surface = lock.create_lock_surface(surface.clone(), output, qh);

        let pool = SlotPool::new(1920 * 1080 * 4, &self.shm)?;
        let id = surface.id().protocol_id();

        self.surfaces.insert(
            id,
            SurfaceView {
                surface,
                output: Some(output.clone()),
                _lock_surface: Some(lock_surface),
                window: None,
                width: 0,
                height: 0,
                is_primary: false,
                has_drawn_visible: false,
                frame_pending: false,
                needs_redraw: false,
                configured: false,
                pool,
            },
        );

        self.update_primary_surface();
        Ok(())
    }

    pub fn update_primary_surface(&mut self) {
        if self.surfaces.is_empty() {
            return;
        }

        let target_str = self
            .target_monitor
            .as_deref()
            .unwrap_or(self.cfg.monitor.target.as_str())
            .trim();

        let mut matched_id = None;

        if !target_str.is_empty() && !target_str.eq_ignore_ascii_case("primary") {
            for (id, view) in &self.surfaces {
                if let Some(ref out) = view.output
                    && let Some(info) = self.output_state.info(out)
                    && let Some(ref name) = info.name
                    && name.eq_ignore_ascii_case(target_str)
                {
                    matched_id = Some(*id);
                    break;
                }
            }
        }

        if matched_id.is_none() {
            for (id, view) in &self.surfaces {
                let is_landscape = if view.configured && view.width > 0 && view.height > 0 {
                    view.width >= view.height
                } else if let Some(ref out) = view.output
                    && let Some(info) = self.output_state.info(out)
                    && let Some(mode) = info.modes.iter().find(|m| m.current)
                {
                    mode.dimensions.0 >= mode.dimensions.1
                } else {
                    false
                };

                if is_landscape {
                    matched_id = Some(*id);
                    break;
                }
            }
        }

        if matched_id.is_none() {
            matched_id = self.surfaces.keys().next().copied();
        }

        let chosen_id = matched_id;
        for (id, view) in self.surfaces.iter_mut() {
            let should_be_primary = Some(*id) == chosen_id;
            if view.is_primary != should_be_primary {
                view.is_primary = should_be_primary;
                view.has_drawn_visible = false;
            }
        }
    }

    fn schedule_animation_timer(&self) {
        self.loop_handle
            .insert_source(
                Timer::from_duration(Duration::from_millis(8)),
                |_deadline, _, app: &mut Self| {
                    app.tick();
                    TimeoutAction::ToDuration(Duration::from_millis(8))
                },
            )
            .expect("Failed to insert animation timer");
    }

    pub fn tick(&mut self) {
        if let Some(res) = self.auth_worker.try_recv() {
            match res {
                AuthResponse::Success => {
                    self.auth_state = AuthState::Success;
                    self.fade.trigger_fade_out();
                }
                AuthResponse::Failure(_err) => {
                    self.auth_state = AuthState::Failure;
                    self.password.zeroize();
                    self.password.clear();
                    self.glide.set_target(0.0);
                    self.shake.trigger();
                }
            }
        }

        let mut media_changed = false;
        if let Some(ref worker) = self.media_worker
            && let Some(update) = worker.try_recv()
        {
            if self.media != update.snapshot {
                self.media = update.snapshot;
                if self.media.is_none() {
                    self.hover_media_prev = false;
                    self.hover_media_play = false;
                    self.hover_media_next = false;
                }
                media_changed = true;
            }
            if let Some(art_opt) = update.artwork_change {
                let art_size = self
                    .cfg
                    .media
                    .artwork_size
                    .min(self.cfg.media.height.max(56.0) - 16.0)
                    .max(28.0) as u32;
                let pix = art_opt.and_then(|img| render_rounded_artwork(&img, art_size, 10.0).ok());
                self.ui.set_artwork(pix);
                media_changed = true;
            }
        }

        let fade_moving = self.fade.update();
        if self.fade.is_done() {
            self.unlock_and_exit();
            return;
        }

        let glide_moving = self.glide.update();
        let shake_moving = self.shake.is_active();

        if glide_moving || shake_moving || fade_moving || media_changed {
            self.redraw_all();
        }
    }

    pub fn redraw_all(&mut self) {
        let fading = self.fade.phase != FadePhase::Visible;
        let surface_ids: Vec<u32> = self
            .surfaces
            .iter_mut()
            .filter_map(|(id, v)| {
                if !v.configured {
                    return None;
                }
                if !fading && !v.is_primary && v.has_drawn_visible {
                    return None;
                }
                if v.frame_pending {
                    v.needs_redraw = true;
                    None
                } else {
                    Some(*id)
                }
            })
            .collect();
        for id in surface_ids {
            self.redraw_surface(id);
        }
    }

    pub fn redraw_surface(&mut self, surface_id: u32) {
        let view = match self.surfaces.get_mut(&surface_id) {
            Some(v) => v,
            None => return,
        };

        if !view.configured || view.width == 0 || view.height == 0 {
            return;
        }

        let w = view.width;
        let h = view.height;
        let stride = (w * 4) as i32;

        let (buffer, canvas) =
            match view
                .pool
                .create_buffer(w as i32, h as i32, stride, wl_shm::Format::Abgr8888)
            {
                Ok(b) => b,
                Err(e) => {
                    tracing::error!("create_buffer failed for {}x{}: {:?}", w, h, e);
                    return;
                }
            };

        let expected_len = (w as usize) * (h as usize) * 4;
        let canvas = if canvas.len() > expected_len {
            &mut canvas[..expected_len]
        } else {
            canvas
        };

        let mut pixmap = match PixmapMut::from_bytes(canvas, w, h) {
            Some(p) => p,
            None => {
                tracing::error!("PixmapMut::from_bytes failed for {}x{}", w, h);
                return;
            }
        };

        let char_count = self.password.chars().count();
        let media_ui = self.media.as_ref().map(|m| MediaUiState {
            title: &m.title,
            artist: &m.artist,
            is_playing: m.status == PlaybackStatus::Playing,
            can_go_previous: m.can_go_previous,
            can_go_next: m.can_go_next,
            can_toggle: m.can_play || m.can_pause,
            hover_prev: self.hover_media_prev,
            hover_play: self.hover_media_play,
            hover_next: self.hover_media_next,
        });
        let state = CardUiState {
            display_name: &self.display_name,
            password_len: char_count,
            password_text: &self.password,
            reveal_password: self.reveal_password,
            hover_peek: self.hover_peek,
            hover_submit: self.hover_submit,
            input_focused: self.input_focused,
            capslock: self.capslock,
            error: self.auth_state == AuthState::Failure,
            fade_opacity: self.fade.opacity(),
            glide: &self.glide,
            shake: &self.shake,
            media: media_ui.as_ref(),
        };

        self.ui
            .render_frame(&mut pixmap, &self.cfg, &state, view.is_primary);

        view.surface
            .frame(&self.qh, FrameCallbackData(view.surface.clone()));
        if let Err(e) = buffer.attach_to(&view.surface) {
            tracing::error!("Failed to attach buffer to surface: {:?}", e);
        }
        view.surface.damage_buffer(0, 0, w as i32, h as i32);
        view.surface.commit();
        let _ = self.conn.flush();

        view.frame_pending = true;
        view.needs_redraw = false;

        view.has_drawn_visible =
            state.fade_opacity >= 0.999 || self.fade.phase == FadePhase::Visible;
    }

    pub fn unlock_and_exit(&mut self) {
        if let Some(lock) = self.session_lock.take() {
            lock.unlock();
            let _ = self.conn.roundtrip();
        }
        self.exit = true;
    }

    fn submit_auth(&mut self) {
        if self.auth_state == AuthState::Verifying {
            return;
        }
        self.auth_state = AuthState::Verifying;
        let secret = Zeroizing::new(self.password.to_string());
        self.auth_worker
            .submit(self.cfg.user.default.clone(), secret);
    }

    fn update_cursor_glide(&mut self) {
        let char_count = self.password.chars().count();
        let target_x = self.ui.compute_dot_x_offset(
            &self.cfg,
            char_count,
            &self.password,
            self.reveal_password,
        );
        self.glide.set_target(target_x);
        self.redraw_all();
    }

    pub fn handle_key(&mut self, event: KeyEvent) {
        match event.keysym {
            Keysym::XF86_AudioPlay | Keysym::XF86_AudioPause => {
                if let Some(ref worker) = self.media_worker {
                    worker.send(MediaCommand::PlayPause);
                }
                return;
            }
            Keysym::XF86_AudioNext => {
                if let Some(ref worker) = self.media_worker {
                    worker.send(MediaCommand::Next);
                }
                return;
            }
            Keysym::XF86_AudioPrev => {
                if let Some(ref worker) = self.media_worker {
                    worker.send(MediaCommand::Previous);
                }
                return;
            }
            _ => {}
        }

        self.input_focused = true;
        match event.keysym {
            Keysym::Return | Keysym::KP_Enter => {
                self.submit_auth();
            }
            Keysym::Escape => {
                if self.dev_escape || self.is_windowed {
                    self.unlock_and_exit();
                    return;
                }
                self.password.zeroize();
                self.password.clear();
                self.auth_state = AuthState::Idle;
                self.update_cursor_glide();
            }
            Keysym::BackSpace => {
                if self.auth_state != AuthState::Verifying && !self.password.is_empty() {
                    self.password.pop();
                    self.auth_state = AuthState::Idle;
                    self.update_cursor_glide();
                }
            }
            _ => {
                if self.auth_state != AuthState::Verifying
                    && let Some(utf8) = event.utf8
                {
                    let filtered: String = utf8.chars().filter(|c| !c.is_control()).collect();
                    if !filtered.is_empty() {
                        self.password.push_str(&filtered);
                        self.auth_state = AuthState::Idle;
                        self.update_cursor_glide();
                    }
                }
            }
        }
    }
}

impl SessionLockHandler for LockApp {
    fn locked(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _session_lock: SessionLock) {
        self.update_primary_surface();
        self.fade.start_fade_in();
        self.redraw_all();
    }

    fn finished(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _session_lock: SessionLock,
    ) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        session_lock_surface: SessionLockSurface,
        configure: SessionLockSurfaceConfigure,
        _serial: u32,
    ) {
        let (w, h) = configure.new_size;
        let id = session_lock_surface.wl_surface().id().protocol_id();
        let mut size_changed = false;
        if let Some(view) = self.surfaces.get_mut(&id) {
            view.configured = true;
            if view.width != w || view.height != h {
                view.width = w;
                view.height = h;
                view.has_drawn_visible = false;
                size_changed = true;
            }
        }
        if w > 0 && h > 0 {
            self.ui.warm_cache(&self.cfg, w, h);
        }
        self.update_primary_surface();
        if size_changed {
            self.redraw_all();
        } else {
            self.redraw_surface(id);
        }
    }
}

impl WindowHandler for LockApp {
    fn request_close(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _window: &Window) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        let new_w = configure.new_size.0.map(|v| v.get()).unwrap_or(960);
        let new_h = configure.new_size.1.map(|v| v.get()).unwrap_or(540);

        for view in self.surfaces.values_mut() {
            if view.window.is_some() {
                view.configured = true;
                if view.width != new_w || view.height != new_h {
                    view.width = new_w;
                    view.height = new_h;
                    view.has_drawn_visible = false;
                }
            }
        }
        self.ui.warm_cache(&self.cfg, new_w, new_h);
        self.update_primary_surface();
        self.fade.start_fade_in();
        self.redraw_all();
    }
}

impl SeatHandler for LockApp {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Keyboard
            && self.keyboard.is_none()
            && let Ok(kbd) = self.seat_state.get_keyboard_with_repeat(
                qh,
                &seat,
                None,
                self.loop_handle.clone(),
                Box::new(|app: &mut LockApp, _kbd, event| {
                    app.handle_key(event);
                }),
            )
        {
            self.keyboard = Some(kbd);
        }

        if cap == Capability::Pointer && self.themed_pointer.is_none() {
            let cursor_surface = self.compositor_state.create_surface(qh);
            if let Ok(themed) = self.seat_state.get_pointer_with_theme::<_, ()>(
                qh,
                &seat,
                self.shm.wl_shm(),
                cursor_surface,
                ThemeSpec::default(),
            ) {
                self.themed_pointer = Some(themed);
            }
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Keyboard
            && let Some(kbd) = self.keyboard.take()
        {
            kbd.release();
        }

        if cap == Capability::Pointer {
            self.themed_pointer = None;
        }
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {
    }
}

impl KeyboardHandler for LockApp {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
        _raw: &[u32],
        _keysyms: &[Keysym],
    ) {
        if !self.input_focused {
            self.input_focused = true;
            self.redraw_all();
        }
    }

    fn leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
    ) {
        if self.input_focused {
            self.input_focused = false;
            self.redraw_all();
        }
    }

    fn press_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        self.handle_key(event);
    }

    fn repeat_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        self.handle_key(event);
    }

    fn release_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _event: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        modifiers: Modifiers,
        _raw: smithay_client_toolkit::seat::keyboard::RawModifiers,
        _layout: u32,
    ) {
        let changed = self.capslock != modifiers.caps_lock;
        self.capslock = modifiers.caps_lock;
        if changed {
            self.redraw_all();
        }
    }
}

impl PointerHandler for LockApp {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.cursor_pos = event.position;
                    let (px, py) = (self.cursor_pos.0 as f32, self.cursor_pos.1 as f32);
                    self.update_pointer_hover(px, py);
                }
                PointerEventKind::Leave { .. } => {
                    if self.hover_peek
                        || self.hover_submit
                        || self.hover_media_prev
                        || self.hover_media_play
                        || self.hover_media_next
                    {
                        self.hover_peek = false;
                        self.hover_submit = false;
                        self.hover_media_prev = false;
                        self.hover_media_play = false;
                        self.hover_media_next = false;
                        self.redraw_all();
                    }
                    self.set_cursor_icon(CursorIcon::Default);
                }
                PointerEventKind::Press { button: 0x110, .. } => {
                    let (px, py) = (self.cursor_pos.0 as f32, self.cursor_pos.1 as f32);
                    self.handle_pointer_click(px, py);
                }
                _ => {}
            }
        }
    }
}

fn rect_contains(rect: tiny_skia::Rect, px: f32, py: f32) -> bool {
    rect.x() <= px
        && px <= rect.x() + rect.width()
        && rect.y() <= py
        && py <= rect.y() + rect.height()
}

impl LockApp {
    fn compute_card_rects(&self) -> Option<(tiny_skia::Rect, tiny_skia::Rect, tiny_skia::Rect)> {
        let primary_view = self.surfaces.values().find(|v| v.is_primary);
        let (screen_w, screen_h) = match primary_view {
            Some(v) if v.configured && v.width > 0 && v.height > 0 => {
                (v.width as f32, v.height as f32)
            }
            _ => (1920.0, 1080.0),
        };

        let card_w = self.cfg.card.width;
        let card_h = compute_card_height(&self.cfg, self.capslock);
        let card_x = ((screen_w - card_w) / 2.0).round();
        let card_y = ((screen_h - card_h) / 2.0).round();

        let card_rect = tiny_skia::Rect::from_xywh(card_x, card_y, card_w, card_h)?;

        let mut content_y = card_y + self.cfg.card.padding_y;
        if self.cfg.card.show_avatar {
            content_y += self.cfg.card.avatar_size + 14.0;
        }
        content_y += 34.0;

        Some(compute_input_row_geometry(card_rect, &self.cfg, content_y))
    }

    fn compute_media_geometry(&self) -> Option<MediaCardGeometry> {
        if !self.cfg.media.enabled || self.media.is_none() {
            return None;
        }
        let primary_view = self.surfaces.values().find(|v| v.is_primary);
        let (screen_w, screen_h) = match primary_view {
            Some(v) => (v.width as f32, v.height as f32),
            None => (1920.0, 1080.0),
        };
        let card_h = compute_card_height(&self.cfg, self.capslock);
        let card_y = ((screen_h - card_h) / 2.0).round();
        compute_media_card_geometry(screen_w, card_y, &self.cfg)
    }

    fn set_cursor_icon(&mut self, icon: CursorIcon) {
        if self.current_cursor != icon {
            self.current_cursor = icon;
            if let Some(ref mut ptr) = self.themed_pointer {
                let _ = ptr.set_cursor(&self.conn, icon);
            }
        }
    }

    fn update_pointer_hover(&mut self, px: f32, py: f32) {
        let Some((input_rect, peek_rect, submit_rect)) = self.compute_card_rects() else {
            return;
        };

        let over_peek = self.cfg.input.show_peek_icon && rect_contains(peek_rect, px, py);
        let over_submit = rect_contains(submit_rect, px, py);
        let over_input = rect_contains(input_rect, px, py);

        let (over_prev, over_play, over_next) = if let Some(ref m) = self.media
            && let Some(geo) = self.compute_media_geometry()
        {
            (
                m.can_go_previous && rect_contains(geo.prev_rect, px, py),
                (m.can_play || m.can_pause) && rect_contains(geo.play_rect, px, py),
                m.can_go_next && rect_contains(geo.next_rect, px, py),
            )
        } else {
            (false, false, false)
        };

        let desired_cursor = if over_peek || over_submit || over_prev || over_play || over_next {
            CursorIcon::Pointer
        } else if over_input {
            CursorIcon::Text
        } else {
            CursorIcon::Default
        };
        self.set_cursor_icon(desired_cursor);

        if self.hover_peek != over_peek
            || self.hover_submit != over_submit
            || self.hover_media_prev != over_prev
            || self.hover_media_play != over_play
            || self.hover_media_next != over_next
        {
            self.hover_peek = over_peek;
            self.hover_submit = over_submit;
            self.hover_media_prev = over_prev;
            self.hover_media_play = over_play;
            self.hover_media_next = over_next;
            self.redraw_all();
        }
    }

    fn handle_pointer_click(&mut self, px: f32, py: f32) {
        if let Some(ref m) = self.media
            && let Some(geo) = self.compute_media_geometry()
            && let Some(ref worker) = self.media_worker
        {
            if m.can_go_previous && rect_contains(geo.prev_rect, px, py) {
                worker.send(MediaCommand::Previous);
                return;
            }
            if (m.can_play || m.can_pause) && rect_contains(geo.play_rect, px, py) {
                worker.send(MediaCommand::PlayPause);
                return;
            }
            if m.can_go_next && rect_contains(geo.next_rect, px, py) {
                worker.send(MediaCommand::Next);
                return;
            }
        }

        let Some((input_rect, peek_rect, submit_rect)) = self.compute_card_rects() else {
            return;
        };

        if self.cfg.input.show_peek_icon && rect_contains(peek_rect, px, py) {
            self.input_focused = true;
            self.reveal_password = !self.reveal_password;
            self.update_cursor_glide();
            return;
        }

        if rect_contains(submit_rect, px, py) {
            self.input_focused = true;
            self.submit_auth();
            return;
        }

        let new_focus = rect_contains(input_rect, px, py);
        if self.input_focused != new_focus {
            self.input_focused = new_focus;
            self.redraw_all();
        }
    }
}

impl CompositorHandler for LockApp {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        let id = surface.id().protocol_id();
        let should_redraw = if let Some(view) = self.surfaces.get_mut(&id) {
            view.frame_pending = false;
            if !view.configured {
                view.needs_redraw = false;
                false
            } else {
                let fading = self.fade.phase != FadePhase::Visible;
                if !fading && !view.is_primary && view.has_drawn_visible {
                    view.needs_redraw = false;
                    false
                } else {
                    view.needs_redraw
                }
            }
        } else {
            false
        };
        if should_redraw {
            self.redraw_surface(id);
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for LockApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        if !self.is_windowed && self.session_lock.is_some() {
            let _ = self.create_lock_surface_for_output(&output, qh);
            self.update_primary_surface();
        }
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        self.update_primary_surface();
        self.redraw_all();
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let removed_ids: Vec<u32> = self
            .surfaces
            .iter()
            .filter(|(_, v)| v.output.as_ref() == Some(&output))
            .map(|(id, _)| *id)
            .collect();

        for id in removed_ids {
            if let Some(mut view) = self.surfaces.remove(&id) {
                if let Some(lock_surface) = view._lock_surface.take() {
                    drop(lock_surface);
                }
                if view.window.is_none() {
                    view.surface.destroy();
                }
            }
        }

        self.update_primary_surface();
        self.redraw_all();
    }
}

impl ShmHandler for LockApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for LockApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

smithay_client_toolkit::delegate_registry!(LockApp);
wayland_client::delegate_noop!(LockApp: ignore wl_buffer::WlBuffer);
smithay_client_toolkit::delegate_dispatch2!(LockApp);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rect_contains_bounds() {
        let rect = tiny_skia::Rect::from_xywh(10.0, 20.0, 100.0, 50.0).unwrap();
        assert!(rect_contains(rect, 10.0, 20.0));
        assert!(rect_contains(rect, 60.0, 45.0));
        assert!(rect_contains(rect, 110.0, 70.0));
        assert!(!rect_contains(rect, 9.9, 20.0));
        assert!(!rect_contains(rect, 10.0, 19.9));
        assert!(!rect_contains(rect, 110.1, 70.0));
        assert!(!rect_contains(rect, 60.0, 70.1));
    }
}
