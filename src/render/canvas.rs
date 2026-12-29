use std::collections::HashMap;

use crate::config::{Config, parse_color};
use crate::render::animations::{CursorGlideState, ShakeAnimation};
use crate::render::text::FontRenderer;
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LinearGradient, Paint, PathBuilder, Pixmap, PixmapMut,
    PixmapPaint, Point, Rect, SpreadMode, Stroke, Transform,
};

#[derive(Debug, Clone)]
pub struct MediaUiState<'a> {
    pub title: &'a str,
    pub artist: &'a str,
    pub is_playing: bool,
    pub can_go_previous: bool,
    pub can_go_next: bool,
    pub can_toggle: bool,
    pub hover_prev: bool,
    pub hover_play: bool,
    pub hover_next: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct MediaCardGeometry {
    pub card_rect: Rect,
    pub artwork_rect: Option<Rect>,
    pub prev_rect: Rect,
    pub play_rect: Rect,
    pub next_rect: Rect,
}

#[derive(Debug, Clone)]
pub struct CardUiState<'a> {
    pub display_name: &'a str,
    pub password_len: usize,
    pub password_text: &'a str,
    pub reveal_password: bool,
    pub hover_peek: bool,
    pub hover_submit: bool,
    pub input_focused: bool,
    pub capslock: bool,
    pub error: bool,
    pub fade_opacity: f32,
    pub glide: &'a CursorGlideState,
    pub shake: &'a ShakeAnimation,
    pub media: Option<&'a MediaUiState<'a>>,
}

pub struct UiRenderer {
    font: FontRenderer,
    source_wallpaper: Option<image::DynamicImage>,
    cached_wallpapers: HashMap<(u32, u32), Pixmap>,
    cached_avatar: Option<Pixmap>,
    cached_artwork: Option<Pixmap>,
}

impl UiRenderer {
    pub fn new() -> anyhow::Result<Self> {
        let font = FontRenderer::load_default()?;
        Ok(Self {
            font,
            source_wallpaper: None,
            cached_wallpapers: HashMap::new(),
            cached_avatar: None,
            cached_artwork: None,
        })
    }

    pub fn set_source_wallpaper(&mut self, img: image::DynamicImage) {
        self.source_wallpaper = Some(img);
        self.cached_wallpapers.clear();
    }

    pub fn set_avatar(&mut self, pixmap: Pixmap) {
        self.cached_avatar = Some(pixmap);
    }

    pub fn set_artwork(&mut self, pixmap: Option<Pixmap>) {
        self.cached_artwork = pixmap;
    }

    pub fn warm_cache(&mut self, cfg: &Config, target_w: u32, target_h: u32) {
        if target_w == 0 || target_h == 0 {
            return;
        }
        let key = (target_w, target_h);
        if self.cached_wallpapers.contains_key(&key) {
            return;
        }
        if let Some(ref wall_img) = self.source_wallpaper
            && let Ok(pix) = crate::render::image::render_wallpaper(
                wall_img,
                target_w,
                target_h,
                cfg.wallpaper.blur_sigma,
                cfg.appearance.backdrop_dim,
            )
        {
            self.cached_wallpapers.insert(key, pix);
        }
    }

    pub fn render_frame(
        &mut self,
        target: &mut PixmapMut,
        cfg: &Config,
        state: &CardUiState,
        is_primary: bool,
    ) {
        let screen_w = target.width() as f32;
        let screen_h = target.height() as f32;
        let target_w = target.width();
        let target_h = target.height();

        self.warm_cache(cfg, target_w, target_h);

        let key = (target_w, target_h);
        if let Some(wall) = self.cached_wallpapers.get(&key) {
            if wall.width() == target_w && wall.height() == target_h {
                target.data_mut().copy_from_slice(wall.data());
            } else {
                let solid = parse_color(&cfg.wallpaper.solid_color, 1.0);
                target.fill(solid);
            }
        } else {
            let solid = parse_color(&cfg.wallpaper.solid_color, 1.0);
            target.fill(solid);
        }

        if is_primary {
            let shake_x = state.shake.offset_x();
            let card_w = cfg.card.width;
            let card_h = compute_card_height(cfg, state.capslock);
            let card_x = ((screen_w - card_w) / 2.0 + shake_x).round();
            let card_y = ((screen_h - card_h) / 2.0).round();

            let has_media = cfg.media.enabled && state.media.is_some();

            if cfg.clock.enabled {
                self.draw_clock(target, cfg, screen_w, screen_h, has_media);
            }

            if has_media
                && let Some(media) = state.media
                && let Some(geo) = compute_media_card_geometry(screen_w, card_y, cfg)
            {
                self.draw_media_card(target, cfg, media, geo);
            }

            if let Some(card_rect) = Rect::from_xywh(card_x, card_y, card_w, card_h) {
                self.draw_card(target, cfg, state, card_rect);
            }
        }

        if state.fade_opacity < 0.999 {
            let scale = (state.fade_opacity.clamp(0.0, 1.0) * 256.0) as u32;
            for chunk in target.data_mut().as_chunks_mut::<4>().0 {
                chunk[0] = ((chunk[0] as u32 * scale) >> 8) as u8;
                chunk[1] = ((chunk[1] as u32 * scale) >> 8) as u8;
                chunk[2] = ((chunk[2] as u32 * scale) >> 8) as u8;
            }
        }
    }

    fn draw_clock(
        &self,
        target: &mut PixmapMut,
        cfg: &Config,
        screen_w: f32,
        screen_h: f32,
        has_media: bool,
    ) {
        let time_str = format_local_time(&cfg.clock.time_format);
        let date_str = format_local_time(&cfg.clock.date_format);
        let subtitle_str = cfg.clock.resolve_subtitle(&cfg.user.default);

        let time_font_size = cfg.clock.time_font_size.max(12.0);
        let date_font_size = cfg.clock.date_font_size.max(10.0);
        let sub_font_size = cfg.clock.subtitle_font_size.max(9.0);

        let time_color = if let Some(ref c) = cfg.clock.time_color {
            parse_color(c, 1.0)
        } else {
            parse_color(&cfg.appearance.text_color, 0.92)
        };

        let date_color = if let Some(ref c) = cfg.clock.date_color {
            parse_color(c, 1.0)
        } else {
            parse_color(&cfg.appearance.muted_color, 0.85)
        };

        let sub_color = if let Some(ref c) = cfg.clock.subtitle_color {
            parse_color(c, 1.0)
        } else {
            parse_color(&cfg.appearance.muted_color, 0.65)
        };

        let (tw, th) = if cfg.clock.time_bold {
            self.font.measure_text_bold(&time_str, time_font_size)
        } else {
            self.font.measure_text(&time_str, time_font_size)
        };
        let (dw, dh) = self.font.measure_text(&date_str, date_font_size);
        let (sw, _) = subtitle_str
            .as_deref()
            .map(|s| self.font.measure_text(s, sub_font_size))
            .unwrap_or((0.0, 0.0));

        let (tx, ty, dx, dy, sx, sy) = match cfg.clock.position.as_str() {
            "top-left" => {
                let x = 48.0;
                let y = 48.0;
                let dy = y + th + 14.0;
                let sy = dy + dh + 10.0;
                (x, y, x, dy, x, sy)
            }
            "top-right" => {
                let tx = screen_w - tw - 48.0;
                let dx = screen_w - dw - 48.0;
                let sx = screen_w - sw - 48.0;
                let y = 48.0;
                let dy = y + th + 14.0;
                let sy = dy + dh + 10.0;
                (tx, y, dx, dy, sx, sy)
            }
            "center" => {
                let card_h = compute_card_height(cfg, false);
                let media_offset = if has_media {
                    cfg.media.height + cfg.media.gap
                } else {
                    0.0
                };
                let center_y = (screen_h - card_h) / 2.0 - media_offset;
                let extra_sub = if subtitle_str.is_some() {
                    sub_font_size + 10.0
                } else {
                    0.0
                };
                let total_clock_h = th + 16.0 + date_font_size + extra_sub;
                let ty = (center_y - total_clock_h - 32.0).max(32.0);
                let tx = (screen_w - tw) / 2.0;
                let dx = (screen_w - dw) / 2.0;
                let dy = ty + th + 14.0;
                let sx = (screen_w - sw) / 2.0;
                let sy = dy + dh + 10.0;
                (tx, ty, dx, dy, sx, sy)
            }
            _ => {
                let tx = (screen_w - tw) / 2.0;
                let ty = (screen_h * 0.18).round();
                let dx = (screen_w - dw) / 2.0;
                let dy = ty + th + 18.0;
                let sx = (screen_w - sw) / 2.0;
                let sy = dy + dh + 10.0;
                (tx, ty, dx, dy, sx, sy)
            }
        };

        if cfg.clock.time_bold {
            self.font
                .draw_text_bold(target, &time_str, tx, ty, time_font_size, time_color);
        } else {
            self.font
                .draw_text(target, &time_str, tx, ty, time_font_size, time_color);
        }
        self.font
            .draw_text(target, &date_str, dx, dy, date_font_size, date_color);

        if let Some(ref sub) = subtitle_str {
            self.font
                .draw_text(target, sub, sx, sy, sub_font_size, sub_color);
        }
    }

    fn draw_media_card(
        &self,
        target: &mut PixmapMut,
        cfg: &Config,
        media: &MediaUiState,
        geo: MediaCardGeometry,
    ) {
        let card_rect = geo.card_rect;
        let card_bg = parse_color(&cfg.card.background_color, cfg.card.opacity);
        let mut bg_paint = Paint::default();
        bg_paint.set_color(card_bg);
        bg_paint.anti_alias = true;

        let card_path = rounded_rect_path(card_rect, cfg.card.border_radius);
        target.fill_path(
            &card_path,
            &bg_paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );

        let border_color = parse_color(&cfg.card.border_color, cfg.card.border_opacity);
        let mut border_paint = Paint::default();
        border_paint.set_color(border_color);
        border_paint.anti_alias = true;
        let stroke = Stroke {
            width: 1.0,
            ..Default::default()
        };
        target.stroke_path(
            &card_path,
            &border_paint,
            &stroke,
            Transform::identity(),
            None,
        );

        let mut text_x = card_rect.x() + 16.0;
        if let Some(art_rect) = geo.artwork_rect {
            if let Some(ref art) = self.cached_artwork {
                target.draw_pixmap(
                    art_rect.x() as i32,
                    art_rect.y() as i32,
                    art.as_ref(),
                    &PixmapPaint::default(),
                    Transform::identity(),
                    None,
                );
            } else {
                let placeholder_bg = parse_color(&cfg.input.background_color, 1.0);
                let mut ph_paint = Paint::default();
                ph_paint.set_color(placeholder_bg);
                ph_paint.anti_alias = true;
                let ph_path = rounded_rect_path(art_rect, 10.0);
                target.fill_path(
                    &ph_path,
                    &ph_paint,
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
                let note_color = parse_color(&cfg.appearance.muted_color, 0.75);
                draw_music_note_icon(target, art_rect, note_color);
            }

            let art_border = rounded_rect_path(art_rect, 10.0);
            let mut art_b_paint = Paint::default();
            art_b_paint.set_color(parse_color(&cfg.card.border_color, 0.25));
            art_b_paint.anti_alias = true;
            target.stroke_path(
                &art_border,
                &art_b_paint,
                &Stroke {
                    width: 1.0,
                    ..Default::default()
                },
                Transform::identity(),
                None,
            );

            text_x = art_rect.x() + art_rect.width() + 12.0;
        }

        let controls_left = geo.prev_rect.x();
        let max_text_w = (controls_left - text_x - 10.0).max(40.0);

        let title_size = 14.0;
        let artist_size = 12.0;
        let has_artist = !media.artist.trim().is_empty();

        let text_color = parse_color(&cfg.appearance.text_color, 1.0);
        let muted_color = parse_color(&cfg.appearance.muted_color, 0.88);

        let title_clipped = self.truncate_text_to_width(media.title, title_size, max_text_w, true);
        if has_artist {
            let block_h = title_size + 6.0 + artist_size;
            let ty = (card_rect.y() + (card_rect.height() - block_h) / 2.0).round();
            self.font
                .draw_text_bold(target, &title_clipped, text_x, ty, title_size, text_color);

            let artist_clipped =
                self.truncate_text_to_width(media.artist, artist_size, max_text_w, false);
            let ay = ty + title_size + 6.0;
            self.font
                .draw_text(target, &artist_clipped, text_x, ay, artist_size, muted_color);
        } else {
            let ty = (card_rect.y() + (card_rect.height() - title_size) / 2.0).round();
            self.font
                .draw_text_bold(target, &title_clipped, text_x, ty, title_size, text_color);
        }

        let accent = parse_color(&cfg.appearance.accent_color, 1.0);
        let accent_text = parse_color(&cfg.appearance.accent_text_color, 1.0);

        let draw_btn_bg = |target: &mut PixmapMut, rect: Rect, hover: bool, filled_accent: bool| {
            let cx = rect.x() + rect.width() / 2.0;
            let cy = rect.y() + rect.height() / 2.0;
            let r = rect.width() / 2.0;
            let mut pb = PathBuilder::new();
            pb.push_circle(cx, cy, r);
            if let Some(circle) = pb.finish() {
                let bg = if filled_accent {
                    let boost = if hover { 1.12 } else { 1.0 };
                    Color::from_rgba(
                        (accent.red() * boost).min(1.0),
                        (accent.green() * boost).min(1.0),
                        (accent.blue() * boost).min(1.0),
                        1.0,
                    )
                    .unwrap()
                } else if hover {
                    parse_color("#3c3836", 0.95)
                } else {
                    Color::from_rgba(0.0, 0.0, 0.0, 0.0).unwrap()
                };
                if bg.alpha() > 0.0 {
                    let mut p = Paint::default();
                    p.set_color(bg);
                    p.anti_alias = true;
                    target.fill_path(&circle, &p, FillRule::Winding, Transform::identity(), None);
                }
            }
        };

        let prev_alpha = if media.can_go_previous { 0.9 } else { 0.35 };
        let next_alpha = if media.can_go_next { 0.9 } else { 0.35 };
        let prev_color = parse_color(
            &cfg.appearance.text_color,
            if media.hover_prev && media.can_go_previous {
                1.0
            } else {
                prev_alpha
            },
        );
        let next_color = parse_color(
            &cfg.appearance.text_color,
            if media.hover_next && media.can_go_next {
                1.0
            } else {
                next_alpha
            },
        );

        draw_btn_bg(
            target,
            geo.prev_rect,
            media.hover_prev && media.can_go_previous,
            false,
        );
        draw_skip_icon(target, geo.prev_rect, false, prev_color);

        draw_btn_bg(
            target,
            geo.play_rect,
            media.hover_play && media.can_toggle,
            true,
        );
        draw_play_pause_icon(target, geo.play_rect, media.is_playing, accent_text);

        draw_btn_bg(
            target,
            geo.next_rect,
            media.hover_next && media.can_go_next,
            false,
        );
        draw_skip_icon(target, geo.next_rect, true, next_color);
    }

    fn truncate_text_to_width(&self, text: &str, px_size: f32, max_w: f32, bold: bool) -> String {
        let measure = |s: &str| {
            if bold {
                self.font.measure_text_bold(s, px_size).0
            } else {
                self.font.measure_text(s, px_size).0
            }
        };
        if measure(text) <= max_w {
            return text.to_string();
        }
        let ellipsis = "...";
        let mut out = String::new();
        for ch in text.chars() {
            let mut candidate = out.clone();
            candidate.push(ch);
            candidate.push_str(ellipsis);
            if measure(&candidate) > max_w {
                break;
            }
            out.push(ch);
        }
        out.push_str(ellipsis);
        out
    }

    fn draw_card(
        &self,
        target: &mut PixmapMut,
        cfg: &Config,
        state: &CardUiState,
        card_rect: Rect,
    ) {
        let cx = card_rect.x();
        let cy = card_rect.y();
        let cw = card_rect.width();

        let card_bg = parse_color(&cfg.card.background_color, cfg.card.opacity);
        let mut bg_paint = Paint::default();
        bg_paint.set_color(card_bg);
        bg_paint.anti_alias = true;

        let card_path = rounded_rect_path(card_rect, cfg.card.border_radius);
        target.fill_path(
            &card_path,
            &bg_paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );

        let border_color = parse_color(&cfg.card.border_color, cfg.card.border_opacity);
        let mut border_paint = Paint::default();
        border_paint.set_color(border_color);
        border_paint.anti_alias = true;
        let stroke = Stroke {
            width: 1.0,
            ..Default::default()
        };
        target.stroke_path(
            &card_path,
            &border_paint,
            &stroke,
            Transform::identity(),
            None,
        );

        let mut content_y = cy + cfg.card.padding_y;

        if cfg.card.show_avatar
            && let Some(ref avatar) = self.cached_avatar
        {
            let av_size = cfg.card.avatar_size;
            let av_x = (cx + (cw - av_size) / 2.0).round();
            let av_y = content_y;
            target.draw_pixmap(
                av_x as i32,
                av_y as i32,
                avatar.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );

            let border_width = cfg.card.avatar_border_width.max(1.0);
            let av_border_col = if let Some(ref c) = cfg.card.avatar_border_color {
                parse_color(c, 1.0)
            } else {
                parse_color(&cfg.appearance.accent_color, 1.0)
            };
            let mut pb = PathBuilder::new();
            pb.push_circle(
                av_x + av_size / 2.0,
                av_y + av_size / 2.0,
                (av_size - border_width) / 2.0,
            );
            if let Some(circle_path) = pb.finish() {
                let mut circle_paint = Paint::default();
                circle_paint.set_color(av_border_col);
                circle_paint.anti_alias = true;
                let stroke = Stroke {
                    width: border_width,
                    ..Default::default()
                };
                target.stroke_path(
                    &circle_path,
                    &circle_paint,
                    &stroke,
                    Transform::identity(),
                    None,
                );
            }

            content_y += av_size + 14.0;
        }

        let name = state.display_name;
        let (nw, _) = self.font.measure_text_bold(name, 19.0);
        let nx = (cx + (cw - nw) / 2.0).round();
        let text_color = parse_color(&cfg.appearance.text_color, 1.0);
        self.font
            .draw_text_bold(target, name, nx, content_y, 19.0, text_color);
        content_y += 34.0;

        let (input_rect, peek_rect, submit_rect) =
            compute_input_row_geometry(card_rect, cfg, content_y);

        self.draw_input_box(target, cfg, state, input_rect, peek_rect);
        self.draw_submit_button(target, cfg, state, submit_rect);

        content_y += cfg.input.height + 14.0;

        if state.capslock && cfg.keyboard.show_capslock_warning {
            let caps_text = "CAPS LOCK";
            let (cw_len, _) = self.font.measure_text(caps_text, 11.0);
            let pill_w = cw_len + 16.0;
            let pill_h = 22.0;
            let pill_x = cx + (cw - pill_w) / 2.0;
            let pill_y = content_y;

            if let Some(pill_rect) = Rect::from_xywh(pill_x, pill_y, pill_w, pill_h) {
                let pill_bg = parse_color(&cfg.appearance.error_color, 0.22);
                let mut pill_paint = Paint::default();
                pill_paint.set_color(pill_bg);
                let path = rounded_rect_path(pill_rect, 11.0);
                target.fill_path(
                    &path,
                    &pill_paint,
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );

                let caps_color = parse_color(&cfg.appearance.error_color, 0.95);
                self.font.draw_text(
                    target,
                    caps_text,
                    pill_x + 8.0,
                    pill_y + 4.0,
                    11.0,
                    caps_color,
                );
            }
        }
    }

    fn draw_submit_button(
        &self,
        target: &mut PixmapMut,
        cfg: &Config,
        state: &CardUiState,
        submit_rect: Rect,
    ) {
        let cx = submit_rect.x() + submit_rect.width() / 2.0;
        let cy = submit_rect.y() + submit_rect.height() / 2.0;
        let radius = submit_rect.width() / 2.0;

        let mut pb = PathBuilder::new();
        pb.push_circle(cx, cy, radius);
        if let Some(circle_path) = pb.finish() {
            let mut bg_color = parse_color(&cfg.appearance.accent_color, 1.0);
            if state.hover_submit {
                bg_color = Color::from_rgba(
                    (bg_color.red() * 1.12).min(1.0),
                    (bg_color.green() * 1.12).min(1.0),
                    (bg_color.blue() * 1.12).min(1.0),
                    1.0,
                )
                .unwrap();
            }
            let mut bg_paint = Paint::default();
            bg_paint.set_color(bg_color);
            bg_paint.anti_alias = true;
            target.fill_path(
                &circle_path,
                &bg_paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );

            if state.hover_submit {
                let mut ring_paint = Paint::default();
                ring_paint.set_color(parse_color(&cfg.appearance.text_color, 0.35));
                ring_paint.anti_alias = true;
                let ring_stroke = Stroke {
                    width: 1.5,
                    ..Default::default()
                };
                target.stroke_path(
                    &circle_path,
                    &ring_paint,
                    &ring_stroke,
                    Transform::identity(),
                    None,
                );
            }
        }

        let icon_color = parse_color(&cfg.appearance.accent_text_color, 1.0);
        let mut icon_pb = PathBuilder::new();
        icon_pb.move_to(cx - 3.0, cy - 6.0);
        icon_pb.line_to(cx + 3.5, cy);
        icon_pb.line_to(cx - 3.0, cy + 6.0);

        if let Some(icon_path) = icon_pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(icon_color);
            paint.anti_alias = true;
            let stroke = Stroke {
                width: 2.2,
                line_cap: LineCap::Round,
                ..Default::default()
            };
            target.stroke_path(&icon_path, &paint, &stroke, Transform::identity(), None);
        }
    }

    fn draw_input_box(
        &self,
        target: &mut PixmapMut,
        cfg: &Config,
        state: &CardUiState,
        input_rect: Rect,
        peek_rect: Rect,
    ) {
        let input_x = input_rect.x();
        let input_y = input_rect.y();
        let input_h = input_rect.height();

        let bg_color = parse_color(&cfg.input.background_color, cfg.input.opacity);
        let mut bg_paint = Paint::default();
        bg_paint.set_color(bg_color);
        bg_paint.anti_alias = true;

        let path = rounded_rect_path(input_rect, cfg.input.border_radius);
        target.fill_path(
            &path,
            &bg_paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );

        // Matching kgreet: input has accent_color (#b8bb26) border when focused
        let border_color = if state.error {
            parse_color(&cfg.appearance.error_color, 0.95)
        } else if state.input_focused {
            if let Some(ref c) = cfg.input.focus_border_color {
                parse_color(c, 1.0)
            } else {
                parse_color(&cfg.appearance.accent_color, 1.0)
            }
        } else {
            parse_color(&cfg.input.border_color, cfg.input.border_opacity)
        };
        let mut border_paint = Paint::default();
        border_paint.set_color(border_color);
        border_paint.anti_alias = true;
        let stroke = Stroke {
            width: if state.error {
                2.0
            } else if state.input_focused {
                1.5
            } else {
                1.0
            },
            ..Default::default()
        };
        target.stroke_path(&path, &border_paint, &stroke, Transform::identity(), None);

        let text_pad_x = 16.0;
        let text_start_x = input_x + text_pad_x;
        let text_end_x = if cfg.input.show_peek_icon {
            peek_rect.x() - 8.0
        } else {
            input_x + input_rect.width() - text_pad_x
        };
        let max_text_w = (text_end_x - text_start_x).max(40.0);
        let baseline_y = input_y + (input_h - 16.0) / 2.0 - 2.0;

        let content_w = self.compute_dot_x_offset(
            cfg,
            state.password_len,
            state.password_text,
            state.reveal_password,
        );
        let scroll_x = (content_w - max_text_w).max(0.0);

        if state.password_len == 0 {
            let placeholder_color = parse_color(&cfg.appearance.muted_color, 0.88);
            self.font.draw_text_clipped(
                target,
                &cfg.input.placeholder,
                text_start_x + 6.0,
                baseline_y,
                14.0,
                placeholder_color,
                (text_start_x, text_end_x),
            );
        } else if state.reveal_password {
            let text_color = parse_color(&cfg.appearance.text_color, 0.95);
            self.font.draw_text_clipped(
                target,
                state.password_text,
                text_start_x - scroll_x,
                baseline_y,
                14.0,
                text_color,
                (text_start_x, text_end_x),
            );
        } else {
            let dot_color = parse_color(&cfg.appearance.text_color, 0.95);
            let (dw, _) = self.font.measure_text(&cfg.input.dot_char, 16.0);
            let step = dw + cfg.input.dot_spacing;
            let mut dot_x = text_start_x - scroll_x;
            for _ in 0..state.password_len {
                if dot_x + dw >= text_start_x && dot_x <= text_end_x {
                    self.font.draw_text_clipped(
                        target,
                        &cfg.input.dot_char,
                        dot_x,
                        baseline_y + 1.0,
                        16.0,
                        dot_color,
                        (text_start_x, text_end_x),
                    );
                }
                dot_x += step;
            }
        }

        if cfg.input.cursor_glide.enabled && state.input_focused {
            self.draw_cursor_glide(
                target,
                cfg,
                state,
                text_start_x,
                scroll_x,
                max_text_w,
                input_y,
                input_h,
            );
        }

        if cfg.input.show_peek_icon {
            if state.hover_peek {
                let pcx = peek_rect.x() + peek_rect.width() / 2.0;
                let pcy = peek_rect.y() + peek_rect.height() / 2.0;
                let mut pb = PathBuilder::new();
                pb.push_circle(pcx, pcy, peek_rect.width() * 0.72);
                if let Some(bg_path) = pb.finish() {
                    let mut bg_paint = Paint::default();
                    bg_paint.set_color(parse_color(&cfg.appearance.text_color, 0.14));
                    bg_paint.anti_alias = true;
                    target.fill_path(
                        &bg_path,
                        &bg_paint,
                        FillRule::Winding,
                        Transform::identity(),
                        None,
                    );
                }
            }

            let peek_color = if state.reveal_password {
                parse_color(&cfg.appearance.accent_color, 0.98)
            } else if state.hover_peek {
                parse_color(&cfg.appearance.text_color, 0.95)
            } else if state.password_len > 0 {
                parse_color(&cfg.appearance.muted_color, 0.85)
            } else {
                parse_color(&cfg.appearance.muted_color, 0.50)
            };
            draw_adwaita_eye_icon(target, peek_rect, state.reveal_password, peek_color);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_cursor_glide(
        &self,
        target: &mut PixmapMut,
        cfg: &Config,
        state: &CardUiState,
        base_x: f32,
        scroll_x: f32,
        max_text_w: f32,
        input_y: f32,
        input_h: f32,
    ) {
        let cursor_h = input_h * 0.44;
        let cursor_y = input_y + (input_h - cursor_h) / 2.0;

        let rel_cursor = (state.glide.cur_x - scroll_x).clamp(0.0, max_text_w);
        let glide_x = base_x + rel_cursor;
        let alpha = 0.96;
        let cursor_color = parse_color(&cfg.input.cursor_glide.color, alpha);

        if let Some((smear_left, smear_w)) = state.glide.current_smear {
            let rel_left = (smear_left - scroll_x).max(0.0);
            let rel_right =
                (smear_left + smear_w - scroll_x).min(max_text_w + cfg.input.cursor_glide.width);
            let clamped_w = (rel_right - rel_left).max(cfg.input.cursor_glide.width);
            if let Some(smear_rect) =
                Rect::from_xywh(base_x + rel_left, cursor_y, clamped_w, cursor_h)
            {
                let tail_color = parse_color(&cfg.input.cursor_glide.color, 0.75 * alpha);
                let moving_right = state.glide.target_x >= state.glide.prev_x;
                let (start_x, end_x) = if moving_right {
                    (smear_rect.x(), smear_rect.x() + smear_rect.width())
                } else {
                    (smear_rect.x() + smear_rect.width(), smear_rect.x())
                };
                let mut smear_paint = Paint {
                    anti_alias: true,
                    ..Default::default()
                };
                if let Some(shader) = LinearGradient::new(
                    Point::from_xy(start_x, cursor_y),
                    Point::from_xy(end_x, cursor_y),
                    vec![
                        GradientStop::new(0.0, tail_color),
                        GradientStop::new(1.0, cursor_color),
                    ],
                    SpreadMode::Pad,
                    Transform::identity(),
                ) {
                    smear_paint.shader = shader;
                } else {
                    smear_paint.set_color(cursor_color);
                }
                let smear_path =
                    rounded_rect_path(smear_rect, cfg.input.cursor_glide.corner_radius);
                target.fill_path(
                    &smear_path,
                    &smear_paint,
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
                return;
            }
        }

        if let Some(cursor_rect) =
            Rect::from_xywh(glide_x, cursor_y, cfg.input.cursor_glide.width, cursor_h)
        {
            let mut cursor_paint = Paint {
                anti_alias: true,
                ..Default::default()
            };
            cursor_paint.set_color(cursor_color);
            let cursor_path = rounded_rect_path(cursor_rect, cfg.input.cursor_glide.corner_radius);
            target.fill_path(
                &cursor_path,
                &cursor_paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }

    pub fn compute_dot_x_offset(
        &self,
        cfg: &Config,
        password_len: usize,
        password_text: &str,
        reveal: bool,
    ) -> f32 {
        if password_len == 0 {
            return 0.0;
        }
        if reveal {
            let (tw, _) = self.font.measure_text(password_text, 14.0);
            tw
        } else {
            let (dw, _) = self.font.measure_text(&cfg.input.dot_char, 16.0);
            let step = dw + cfg.input.dot_spacing;
            step * password_len as f32
        }
    }
}

pub fn compute_media_card_geometry(
    screen_w: f32,
    card_y: f32,
    cfg: &Config,
) -> Option<MediaCardGeometry> {
    let w = cfg.card.width;
    let h = cfg.media.height.max(56.0);
    let x = ((screen_w - w) / 2.0).round();
    let y = (card_y - cfg.media.gap - h).round().max(8.0);
    let card_rect = Rect::from_xywh(x, y, w, h)?;

    let pad_x = 14.0;
    let artwork_rect = if cfg.media.show_artwork {
        let art_size = cfg.media.artwork_size.min(h - 16.0).max(28.0);
        let art_y = (y + (h - art_size) / 2.0).round();
        Rect::from_xywh(x + pad_x, art_y, art_size, art_size)
    } else {
        None
    };

    let btn_size = 32.0;
    let btn_gap = 6.0;
    let btn_y = (y + (h - btn_size) / 2.0).round();
    let next_x = x + w - pad_x - btn_size;
    let play_x = next_x - btn_gap - btn_size;
    let prev_x = play_x - btn_gap - btn_size;

    let prev_rect = Rect::from_xywh(prev_x, btn_y, btn_size, btn_size)?;
    let play_rect = Rect::from_xywh(play_x, btn_y, btn_size, btn_size)?;
    let next_rect = Rect::from_xywh(next_x, btn_y, btn_size, btn_size)?;

    Some(MediaCardGeometry {
        card_rect,
        artwork_rect,
        prev_rect,
        play_rect,
        next_rect,
    })
}

fn draw_play_pause_icon(target: &mut PixmapMut, rect: Rect, is_playing: bool, color: Color) {
    let cx = rect.x() + rect.width() / 2.0;
    let cy = rect.y() + rect.height() / 2.0;
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;

    if is_playing {
        let bar_w = 3.5;
        let bar_h = 12.0;
        let gap = 3.5;
        let left_x = cx - gap / 2.0 - bar_w;
        let right_x = cx + gap / 2.0;
        let top_y = cy - bar_h / 2.0;
        if let Some(r1) = Rect::from_xywh(left_x, top_y, bar_w, bar_h) {
            let p1 = rounded_rect_path(r1, 1.2);
            target.fill_path(&p1, &paint, FillRule::Winding, Transform::identity(), None);
        }
        if let Some(r2) = Rect::from_xywh(right_x, top_y, bar_w, bar_h) {
            let p2 = rounded_rect_path(r2, 1.2);
            target.fill_path(&p2, &paint, FillRule::Winding, Transform::identity(), None);
        }
    } else {
        let mut pb = PathBuilder::new();
        pb.move_to(cx - 4.0, cy - 6.5);
        pb.line_to(cx + 6.0, cy);
        pb.line_to(cx - 4.0, cy + 6.5);
        pb.close();
        if let Some(path) = pb.finish() {
            target.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
}

fn draw_skip_icon(target: &mut PixmapMut, rect: Rect, forward: bool, color: Color) {
    let cx = rect.x() + rect.width() / 2.0;
    let cy = rect.y() + rect.height() / 2.0;
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;

    let dir = if forward { 1.0 } else { -1.0 };
    let mut pb = PathBuilder::new();
    pb.move_to(cx - 5.0 * dir, cy - 5.0);
    pb.line_to(cx + 3.0 * dir, cy);
    pb.line_to(cx - 5.0 * dir, cy + 5.0);
    pb.close();
    if let Some(path) = pb.finish() {
        target.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }

    let bar_x = if forward { cx + 3.2 } else { cx - 5.2 };
    if let Some(bar_rect) = Rect::from_xywh(bar_x, cy - 5.0, 2.0, 10.0) {
        let bar_path = rounded_rect_path(bar_rect, 0.8);
        target.fill_path(
            &bar_path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

fn draw_music_note_icon(target: &mut PixmapMut, rect: Rect, color: Color) {
    let cx = rect.x() + rect.width() / 2.0;
    let cy = rect.y() + rect.height() / 2.0;
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;

    let mut pb = PathBuilder::new();
    pb.push_circle(cx - 4.5, cy + 5.5, 3.2);
    pb.push_circle(cx + 4.5, cy + 3.5, 3.2);
    if let Some(heads) = pb.finish() {
        target.fill_path(&heads, &paint, FillRule::Winding, Transform::identity(), None);
    }

    let stroke = Stroke {
        width: 2.0,
        line_cap: LineCap::Round,
        ..Default::default()
    };
    let mut stem = PathBuilder::new();
    stem.move_to(cx - 2.0, cy + 5.0);
    stem.line_to(cx - 2.0, cy - 7.5);
    stem.line_to(cx + 7.0, cy - 9.5);
    stem.line_to(cx + 7.0, cy + 3.0);
    if let Some(path) = stem.finish() {
        target.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

pub fn compute_card_height(cfg: &Config, capslock: bool) -> f32 {
    let mut h = cfg.card.padding_y * 2.0;
    if cfg.card.show_avatar {
        h += cfg.card.avatar_size + 14.0;
    }
    h += 34.0;
    h += cfg.input.height;
    if capslock && cfg.keyboard.show_capslock_warning {
        h += 28.0;
    }
    h.round()
}

pub fn compute_input_row_geometry(
    card_rect: Rect,
    cfg: &Config,
    content_y: f32,
) -> (Rect, Rect, Rect) {
    let row_x = card_rect.x() + cfg.card.padding_x;
    let row_w = card_rect.width() - (cfg.card.padding_x * 2.0);
    let row_h = cfg.input.height;

    let btn_size = row_h;
    let gap = 10.0;
    let input_w = (row_w - btn_size - gap).max(100.0);

    let input_rect = Rect::from_xywh(row_x, content_y, input_w, row_h).unwrap();
    let submit_rect =
        Rect::from_xywh(row_x + input_w + gap, content_y, btn_size, btn_size).unwrap();

    let peek_size = 20.0;
    let peek_x = input_rect.x() + input_rect.width() - peek_size - 11.0;
    let peek_y = input_rect.y() + (input_rect.height() - peek_size) / 2.0;
    let peek_rect = Rect::from_xywh(peek_x, peek_y, peek_size, peek_size).unwrap();

    (input_rect, peek_rect, submit_rect)
}

fn draw_adwaita_eye_icon(target: &mut PixmapMut, rect: Rect, revealed: bool, color: Color) {
    let s = (rect.width() / 16.0).min(rect.height() / 16.0);
    let sx = rect.x() + (rect.width() - 16.0 * s) / 2.0;
    let sy = rect.y() + (rect.height() - 16.0 * s) / 2.0;

    let mut pb = PathBuilder::new();

    // Adwaita view-reveal-symbolic uses EvenOdd fill across contour, cutout ring, and pupil.
    pb.move_to(sx + 8.0 * s, sy + 2.0 * s);
    pb.cubic_to(
        sx + 4.3515 * s,
        sy + 2.0039 * s,
        sx + 1.1680 * s,
        sy + 4.4766 * s,
        sx + 0.2617 * s,
        sy + 8.0078 * s,
    );
    pb.cubic_to(
        sx + 1.1758 * s,
        sy + 11.5351 * s,
        sx + 4.3594 * s,
        sy + 13.9961 * s,
        sx + 8.0 * s,
        sy + 14.0 * s,
    );
    pb.cubic_to(
        sx + 11.6484 * s,
        sy + 13.9961 * s,
        sx + 14.8320 * s,
        sy + 11.5351 * s,
        sx + 15.7383 * s,
        sy + 8.0078 * s,
    );
    pb.cubic_to(
        sx + 14.8242 * s,
        sy + 4.4648 * s,
        sx + 11.6406 * s,
        sy + 2.0039 * s,
        sx + 8.0 * s,
        sy + 2.0 * s,
    );
    pb.close();

    pb.move_to(sx + 8.0 * s, sy + 4.0 * s);
    pb.cubic_to(
        sx + 10.2109 * s,
        sy + 4.0 * s,
        sx + 12.0 * s,
        sy + 5.7891 * s,
        sx + 12.0 * s,
        sy + 8.0 * s,
    );
    pb.cubic_to(
        sx + 12.0 * s,
        sy + 10.2109 * s,
        sx + 10.2109 * s,
        sy + 12.0 * s,
        sx + 8.0 * s,
        sy + 12.0 * s,
    );
    pb.cubic_to(
        sx + 5.7891 * s,
        sy + 12.0 * s,
        sx + 4.0 * s,
        sy + 10.2109 * s,
        sx + 4.0 * s,
        sy + 8.0 * s,
    );
    pb.cubic_to(
        sx + 4.0 * s,
        sy + 5.7891 * s,
        sx + 5.7891 * s,
        sy + 4.0 * s,
        sx + 8.0 * s,
        sy + 4.0 * s,
    );
    pb.close();

    pb.move_to(sx + 8.0 * s, sy + 6.0 * s);
    pb.cubic_to(
        sx + 6.8945 * s,
        sy + 6.0 * s,
        sx + 6.0 * s,
        sy + 6.8945 * s,
        sx + 6.0 * s,
        sy + 8.0 * s,
    );
    pb.cubic_to(
        sx + 6.0 * s,
        sy + 9.1055 * s,
        sx + 6.8945 * s,
        sy + 10.0 * s,
        sx + 8.0 * s,
        sy + 10.0 * s,
    );
    pb.cubic_to(
        sx + 9.1055 * s,
        sy + 10.0 * s,
        sx + 10.0 * s,
        sy + 9.1055 * s,
        sx + 10.0 * s,
        sy + 8.0 * s,
    );
    pb.cubic_to(
        sx + 10.0 * s,
        sy + 6.8945 * s,
        sx + 9.1055 * s,
        sy + 6.0 * s,
        sx + 8.0 * s,
        sy + 6.0 * s,
    );
    pb.close();

    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        target.fill_path(
            &path,
            &paint,
            FillRule::EvenOdd,
            Transform::identity(),
            None,
        );
    }

    if revealed {
        let mut slash_pb = PathBuilder::new();
        slash_pb.move_to(sx + 1.5312 * s, sy + 0.4687 * s);
        slash_pb.line_to(sx + 15.5312 * s, sy + 14.4687 * s);
        if let Some(slash_path) = slash_pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(color);
            paint.anti_alias = true;
            let stroke = Stroke {
                width: 1.8 * s,
                line_cap: LineCap::Round,
                ..Default::default()
            };
            target.stroke_path(&slash_path, &paint, &stroke, Transform::identity(), None);
        }
    }
}

fn rounded_rect_path(rect: Rect, radius: f32) -> tiny_skia::Path {
    let mut pb = PathBuilder::new();
    let r = radius.min(rect.width() / 2.0).min(rect.height() / 2.0);
    let k = r * 0.552_284_8;

    let x = rect.x();
    let y = rect.y();
    let w = rect.width();
    let h = rect.height();

    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();

    pb.finish().unwrap()
}

pub fn format_local_time(fmt: &str) -> String {
    let mut t: libc::time_t = 0;
    unsafe {
        libc::time(&mut t);
    }
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        if libc::localtime_r(&t, &mut tm).is_null() {
            return String::new();
        }
    }
    let Ok(c_fmt) = std::ffi::CString::new(fmt) else {
        return String::new();
    };
    let mut buf = [0u8; 128];
    let len = unsafe {
        libc::strftime(
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            c_fmt.as_ptr(),
            &tm,
        )
    };
    if len == 0 {
        return String::new();
    }
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_card_height_varies_with_capslock_and_avatar() {
        let mut cfg = Config::default();
        let h_base = compute_card_height(&cfg, false);
        let h_caps = compute_card_height(&cfg, true);
        assert!(h_caps > h_base);

        cfg.card.show_avatar = false;
        let h_no_avatar = compute_card_height(&cfg, false);
        assert!(h_no_avatar < h_base);
    }

    #[test]
    fn test_compute_input_row_geometry_within_card() {
        let cfg = Config::default();
        let card_rect = Rect::from_xywh(100.0, 100.0, cfg.card.width, 240.0).unwrap();
        let (input_rect, peek_rect, submit_rect) =
            compute_input_row_geometry(card_rect, &cfg, 180.0);

        assert!(input_rect.x() >= card_rect.x());
        assert!(submit_rect.x() > input_rect.x() + input_rect.width());
        assert!(submit_rect.x() + submit_rect.width() <= card_rect.x() + card_rect.width());
        assert!(peek_rect.x() > input_rect.x());
        assert!(peek_rect.x() + peek_rect.width() <= input_rect.x() + input_rect.width());
    }

    #[test]
    fn test_format_local_time_non_empty() {
        let t = format_local_time("%H:%M");
        assert_eq!(t.len(), 5);
        assert!(t.contains(':'));
    }

    #[test]
    fn test_render_frame_smoke() {
        let mut renderer = UiRenderer::new().expect("Font load failed");
        let cfg = Config::default();
        let glide = CursorGlideState::new(150);
        let shake = ShakeAnimation::new();

        let mut pixmap = Pixmap::new(1280, 720).unwrap();
        let mut pm = pixmap.as_mut();

        let long_utf8 = "\u{043f}\u{0430}\u{0440}\u{043e}\u{043b}\u{044c}_very_long_password_string_1234567890_overflow_test";
        let state = CardUiState {
            display_name: "Test User",
            password_len: long_utf8.chars().count(),
            password_text: long_utf8,
            reveal_password: true,
            hover_peek: true,
            hover_submit: true,
            input_focused: true,
            capslock: true,
            error: false,
            fade_opacity: 1.0,
            glide: &glide,
            shake: &shake,
            media: None,
        };

        renderer.render_frame(&mut pm, &cfg, &state, true);

        // Verify rendering with active media card
        let media = MediaUiState {
            title: "Make Me a Memory (Very Long Title For Truncation Test)",
            artist: "Grover Washington, Jr.",
            is_playing: true,
            can_go_previous: true,
            can_go_next: true,
            can_toggle: true,
            hover_prev: false,
            hover_play: true,
            hover_next: false,
        };
        let mut media_state = state.clone();
        media_state.media = Some(&media);
        renderer.render_frame(&mut pm, &cfg, &media_state, true);
        assert!(pixmap.data().iter().any(|&b| b != 0));

        // When fade_opacity is 0.0, output should be fully black.
        let mut black_pixmap = Pixmap::new(320, 240).unwrap();
        let mut black_pm = black_pixmap.as_mut();
        let mut black_state = state.clone();
        black_state.fade_opacity = 0.0;
        renderer.render_frame(&mut black_pm, &cfg, &black_state, false);
        for chunk in black_pixmap.data().as_chunks::<4>().0 {
            assert_eq!(chunk[0], 0);
            assert_eq!(chunk[1], 0);
            assert_eq!(chunk[2], 0);
        }
    }
}
