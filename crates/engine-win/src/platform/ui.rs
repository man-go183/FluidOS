//! Retained native UI tree for experience windows: layout, clipping, hover,
//! native cursors and Rust-side property/color animations. No browser engine.
//!
//! Immediate-mode `DrawCommand`s still work alongside this tree; when a tree
//! has elements, they are painted after the command list in the same D2D frame.

use super::{color_to_d2d, draw_text, err, load_bitmap, CoreResult, NativeWindow};
use crate::{
    Color, CoreError, CursorStyle, Easing, ElementKind, ElementSpec, LayoutAlign,
    LayoutDirection, LayoutJustify, TextOptions, UiValue,
};
use std::collections::HashMap;
use std::path::PathBuf;
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_ELLIPSE,
    ID2D1Bitmap,
    ID2D1RenderTarget,
};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F, D2D_POINT_2F};
use windows::Win32::Graphics::DirectWrite::IDWriteTextFormat;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnimProp {
    X,
    Y,
    Width,
    Height,
    Radius,
    Opacity,
    TextSize,
    ImageOpacity,
}

#[derive(Debug, Clone)]
struct Anim {
    prop: AnimProp,
    from: f32,
    to: f32,
    start_ms: u64,
    duration_ms: u32,
    delay_ms: u32,
    easing: Easing,
}

#[derive(Debug, Clone)]
struct ColorAnim {
    from: Color,
    to: Color,
    start_ms: u64,
    duration_ms: u32,
    easing: Easing,
}

#[derive(Debug, Clone)]
pub struct Element {
    pub id: u64,
    pub spec: ElementSpec,
    pub children: Vec<Element>,
    pub hover: bool,
    effective_fill: Option<Color>,
    fill_anim: Option<ColorAnim>,
    anims: Vec<Anim>,
    /// Resolved layout rectangle (filled by `layout`).
    rx: f32,
    ry: f32,
    rw: f32,
    rh: f32,
}

impl Element {
    fn new(id: u64, spec: ElementSpec) -> Self {
        Self {
            id,
            effective_fill: spec.fill,
            spec,
            children: Vec::new(),
            hover: false,
            fill_anim: None,
            anims: Vec::new(),
            rx: 0.0,
            ry: 0.0,
            rw: 0.0,
            rh: 0.0,
        }
    }

    fn find(&self, id: u64) -> Option<&Element> {
        if self.id == id {
            return Some(self);
        }
        for child in &self.children {
            if let Some(found) = child.find(id) {
                return Some(found);
            }
        }
        None
    }

    fn find_mut(&mut self, id: u64) -> Option<&mut Element> {
        if self.id == id {
            return Some(self);
        }
        for child in &mut self.children {
            if let Some(found) = child.find_mut(id) {
                return Some(found);
            }
        }
        None
    }

    fn remove(&mut self, id: u64) -> bool {
        if let Some(pos) = self.children.iter().position(|c| c.id == id) {
            self.children.remove(pos);
            return true;
        }
        for child in &mut self.children {
            if child.remove(id) {
                return true;
            }
        }
        false
    }

    fn transition_from(&mut self, prop: AnimProp, to: f32, duration_ms: u32, easing: Easing, now_ms: u64) {
        let from = match prop {
            AnimProp::X => self.spec.x,
            AnimProp::Y => self.spec.y,
            AnimProp::Width => self.spec.width,
            AnimProp::Height => self.spec.height,
            AnimProp::Radius => self.spec.radius,
            AnimProp::Opacity => self.spec.opacity,
            AnimProp::TextSize => self.spec.text_size,
            AnimProp::ImageOpacity => self.spec.image_opacity,
        };
        self.anims.retain(|a| a.prop != prop);
        if duration_ms == 0 || (from - to).abs() < 0.0001 {
            self.apply_num(prop, to);
            return;
        }
        self.anims.push(Anim { prop, from, to, start_ms: now_ms, duration_ms, delay_ms: 0, easing });
    }

    fn apply_num(&mut self, prop: AnimProp, value: f32) {
        match prop {
            AnimProp::X => self.spec.x = value,
            AnimProp::Y => self.spec.y = value,
            AnimProp::Width => self.spec.width = value,
            AnimProp::Height => self.spec.height = value,
            AnimProp::Radius => self.spec.radius = value,
            AnimProp::Opacity => self.spec.opacity = value.clamp(0.0, 1.0),
            AnimProp::TextSize => self.spec.text_size = value.max(1.0),
            AnimProp::ImageOpacity => self.spec.image_opacity = value.clamp(0.0, 1.0),
        }
    }

    fn animate_color(&mut self, to: Color, duration_ms: u32, easing: Easing, now_ms: u64) {
        let from = self.effective_fill.unwrap_or(to);
        if duration_ms == 0 {
            self.effective_fill = Some(to);
            self.fill_anim = None;
            return;
        }
        self.fill_anim = Some(ColorAnim { from, to, start_ms: now_ms, duration_ms, easing });
    }

    fn step(&mut self, now_ms: u64) -> bool {
        let mut active = false;
        let mut i = 0;
        while i < self.anims.len() {
            let (prop, from, to, start_ms, delay_ms, duration_ms, easing) = {
                let a = &self.anims[i];
                (a.prop, a.from, a.to, a.start_ms, a.delay_ms, a.duration_ms, a.easing)
            };
            let elapsed = now_ms.saturating_sub(start_ms + delay_ms as u64);
            let t = if duration_ms == 0 {
                1.0
            } else {
                (elapsed as f32 / duration_ms as f32).clamp(0.0, 1.0)
            };
            let eased = ease(easing, t);
            self.apply_num(prop, from + (to - from) * eased);
            if t < 1.0 {
                active = true;
                i += 1;
            } else {
                self.anims.remove(i);
            }
        }
        if let Some(ca) = &self.fill_anim {
            let elapsed = now_ms.saturating_sub(ca.start_ms);
            let t = if ca.duration_ms == 0 {
                1.0
            } else {
                (elapsed as f32 / ca.duration_ms as f32).clamp(0.0, 1.0)
            };
            let e = ease(ca.easing, t);
            self.effective_fill = Some(lerp_color(ca.from, ca.to, e));
            if t < 1.0 {
                active = true;
            } else {
                self.fill_anim = None;
            }
        }
        for child in &mut self.children {
            active |= child.step(now_ms);
        }
        active
    }

    fn contains(&self, x: f32, y: f32) -> bool {
        let l = self.rx;
        let t = self.ry;
        let r = self.rx + self.rw;
        let b = self.ry + self.rh;
        if self.rw <= 0.0 || self.rh <= 0.0 || x < l || y < t || x > r || y > b {
            return false;
        }
        if self.spec.kind == ElementKind::Ellipse {
            let cx = l + self.rw / 2.0;
            let cy = t + self.rh / 2.0;
            let rx = self.rw / 2.0;
            let ry = self.rh / 2.0;
            if rx > 0.0 && ry > 0.0 {
                let dx = (x - cx) / rx;
                let dy = (y - cy) / ry;
                return dx * dx + dy * dy <= 1.0;
            }
        }
        true
    }

    /// Reverse draw order (topmost first), clipped by ancestor clip rects.
    fn hit_test(&self, x: f32, y: f32, clip: (f32, f32, f32, f32)) -> Option<u64> {
        if !self.spec.visible {
            return None;
        }
        let clipped = (
            clip.0.max(self.rx),
            clip.1.max(self.ry),
            clip.2.min(self.rx + self.rw),
            clip.3.min(self.ry + self.rh),
        );
        let own_clip = if self.spec.clip || self.spec.layout.clip {
            clipped
        } else {
            clip
        };
        if !(x >= clipped.0 && y >= clipped.1 && x <= clipped.2 && y <= clipped.3) {
            return None;
        }
        for child in self.children.iter().rev() {
            if let Some(id) = child.hit_test(x, y, own_clip) {
                return Some(id);
            }
        }
        if self.spec.kind != ElementKind::Container && self.contains(x, y) {
            Some(self.id)
        } else {
            None
        }
    }

    fn layout(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.rx = x;
        self.ry = y;
        self.rw = w;
        self.rh = h;
        let dir = self.spec.layout.direction;
        if dir == LayoutDirection::None {
            for child in &mut self.children {
                let cx = x + child.spec.x;
                let cy = y + child.spec.y;
                let cw = if child.spec.width > 0.0 { child.spec.width } else { w };
                let ch = if child.spec.height > 0.0 { child.spec.height } else { h };
                child.layout(cx, cy, cw, ch);
            }
            return;
        }
        let pad = self.spec.layout.padding;
        let content_x = x + pad[3];
        let content_y = y + pad[0];
        let content_w = (w - pad[1] - pad[3]).max(0.0);
        let content_h = (h - pad[0] - pad[2]).max(0.0);
        let gap = self.spec.layout.gap;
        let row = dir == LayoutDirection::Row;
        let total_gap = gap * (self.children.len().saturating_sub(1) as f32);
        let main_extent = if row { content_w } else { content_h };
        let sizes: Vec<(f32, f32)> = self.children.iter().map(|c| {
            let m = if row {
                if c.spec.width > 0.0 { c.spec.width } else { 0.0 }
            } else if c.spec.height > 0.0 {
                c.spec.height
            } else {
                0.0
            };
            let cross = if row {
                if c.spec.height > 0.0 { c.spec.height } else { content_h }
            } else if c.spec.width > 0.0 {
                c.spec.width
            } else {
                content_w
            };
            (m, cross)
        }).collect();
        let used_main: f32 = sizes.iter().map(|(m, _)| *m).sum::<f32>() + total_gap;
        let extra = (main_extent - used_main).max(0.0);
        let mut cursor = match self.spec.layout.justify {
            LayoutJustify::Start => 0.0,
            LayoutJustify::Center => extra / 2.0,
            LayoutJustify::End => extra,
            LayoutJustify::SpaceBetween => {
                if self.children.len() > 1 && used_main < main_extent {
                    gap + (main_extent - sizes.iter().map(|(m, _)| *m).sum::<f32>()) / (self.children.len() - 1) as f32
                } else {
                    gap
                }
            }
        };
        let step_gap = if matches!(self.spec.layout.justify, LayoutJustify::SpaceBetween) && self.children.len() > 1 && used_main < main_extent {
            (main_extent - sizes.iter().map(|(m, _)| *m).sum::<f32>()) / (self.children.len() - 1) as f32
        } else { gap };
        for (i, child) in self.children.iter_mut().enumerate() {
            let (m, mut cross) = sizes[i];
            let cross_extent = if row { content_h } else { content_w };
            if self.spec.layout.align == LayoutAlign::Stretch {
                cross = cross_extent;
            }
            let cross_off = match self.spec.layout.align {
                LayoutAlign::Start | LayoutAlign::Stretch => 0.0,
                LayoutAlign::Center => ((cross_extent - cross) / 2.0).max(0.0),
                LayoutAlign::End => (cross_extent - cross).max(0.0),
            };
            let (cx, cy, cw, ch) = if row {
                (content_x + cursor, content_y + cross_off, m, cross)
            } else {
                (content_x + cross_off, content_y + cursor, cross, m)
            };
            child.layout(cx, cy, cw, ch);
            cursor += m + step_gap;
        }
    }

    fn render(
        &self,
        formats: &mut HashMap<(String, u32, u16, bool, String, u8), IDWriteTextFormat>,
        images: &mut HashMap<PathBuf, ID2D1Bitmap>,
        target: &ID2D1RenderTarget,
        clip: (f32, f32, f32, f32),
    ) {
        if !self.spec.visible || self.rw <= 0.0 || self.rh <= 0.0 {
            return;
        }
        let clipped = (
            clip.0.max(self.rx),
            clip.1.max(self.ry),
            clip.2.min(self.rx + self.rw),
            clip.3.min(self.ry + self.rh),
        );
        if clipped.2 <= clipped.0 || clipped.3 <= clipped.1 {
            return;
        }
        let use_clip = self.spec.clip || self.spec.layout.clip;
        let rect = D2D_RECT_F {
            left: clipped.0,
            top: clipped.1,
            right: clipped.2,
            bottom: clipped.3,
        };
        unsafe {
            if use_clip {
                let _ = target.PushAxisAlignedClip(&rect, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            }
            self.paint_self(formats, images, target);
            for child in &self.children {
                child.render(formats, images, target, if use_clip { clipped } else { clip });
            }
            if use_clip {
                let _ = target.PopAxisAlignedClip();
            }
        }
    }

    fn paint_self(
        &self,
        formats: &mut HashMap<(String, u32, u16, bool, String, u8), IDWriteTextFormat>,
        images: &mut HashMap<PathBuf, ID2D1Bitmap>,
        target: &ID2D1RenderTarget,
    ) {
        let alpha = self.spec.opacity.clamp(0.0, 1.0);
        let fill = self.effective_fill.map(|c| Color { a: (c.a as f32 * alpha).clamp(0.0, 255.0) as u8, ..c });
        unsafe {
            match self.spec.kind {
                ElementKind::Container | ElementKind::Text | ElementKind::Image => {}
                ElementKind::Rect => {
                    let Some(c) = fill else { return };
                    let col = color_to_d2d(c);
                    if let Ok(brush) = target.CreateSolidColorBrush(&col, None) {
                        target.FillRectangle(&D2D_RECT_F {
                            left: self.rx,
                            top: self.ry,
                            right: self.rx + self.rw,
                            bottom: self.ry + self.rh,
                        }, &brush);
                    }
                }
                ElementKind::RoundedRect => {
                    let Some(c) = fill else { return };
                    let col = color_to_d2d(c);
                    if let Ok(brush) = target.CreateSolidColorBrush(&col, None) {
                        target.FillRoundedRectangle(
                            &windows::Win32::Graphics::Direct2D::D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: self.rx,
                                    top: self.ry,
                                    right: self.rx + self.rw,
                                    bottom: self.ry + self.rh,
                                },
                                radiusX: self.spec.radius,
                                radiusY: self.spec.radius,
                            },
                            &brush,
                        );
                    }
                }
                ElementKind::Ellipse => {
                    let Some(c) = fill else { return };
                    let col = color_to_d2d(c);
                    if let Ok(brush) = target.CreateSolidColorBrush(&col, None) {
                        target.FillEllipse(
                            &D2D1_ELLIPSE {
                                point: D2D_POINT_2F {
                                    x: self.rx + self.rw / 2.0,
                                    y: self.ry + self.rh / 2.0,
                                },
                                radiusX: self.rw / 2.0,
                                radiusY: self.rh / 2.0,
                            },
                            &brush,
                        );
                    }
                }
            }
            if self.spec.kind == ElementKind::Text && !self.spec.text.is_empty() {
                let Some(c) = fill else { return };
                let opts = self.spec.text_opts.clone();
                if let Err(e) = draw_text(
                    formats,
                    target,
                    &self.spec.text,
                    self.rx,
                    self.ry,
                    self.rw,
                    self.rh.max(self.spec.text_size * 1.9),
                    self.spec.text_size,
                    c,
                    &opts,
                ) {
                    tracing::warn!(error = %e, "retained text draw failed");
                }
            }
            if self.spec.kind == ElementKind::Image {
                if let Some(path) = &self.spec.image {
                    if !images.contains_key(path) {
                        match load_bitmap(target, path) {
                            Ok(bmp) => { images.insert(path.clone(), bmp); }
                            Err(e) => tracing::warn!(error = %e, path = %path.display(), "retained image skipped"),
                        }
                    }
                    if let Some(bmp) = images.get(path) {
                        target.DrawBitmap(
                            bmp,
                            Some(&D2D_RECT_F {
                                left: self.rx,
                                top: self.ry,
                                right: self.rx + self.rw,
                                bottom: self.ry + self.rh,
                            }),
                            (self.spec.image_opacity * self.spec.opacity).clamp(0.0, 1.0),
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    }
                }
            }
        }
    }
}

pub struct UiTree {
    next_id: u64,
    pub root: Element,
}

impl UiTree {
    pub fn new() -> Self {
        Self {
            next_id: 2,
            root: Element::new(1, ElementSpec {
                kind: ElementKind::Container,
                ..ElementSpec::default()
            }),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.root.children.is_empty()
    }

    pub fn create(&mut self, parent: u64, spec: ElementSpec) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let node = Element::new(id, spec);
        if let Some(p) = self.root.find_mut(parent) {
            p.children.push(node);
        } else {
            self.root.children.push(node);
        }
        id
    }

    pub fn append(&mut self, parent: u64, child: u64) -> CoreResult<()> {
        if parent == child {
            return Err(err("ui append: cannot parent an element to itself"));
        }
        // Find and detach the child first.
        let node = self.detach(child).ok_or_else(|| err(format!("ui append: child {child} not found")))?;
        if let Some(p) = self.root.find_mut(parent) {
            p.children.push(node);
            Ok(())
        } else {
            Err(err(format!("ui append: parent {parent} not found")))
        }
    }

    fn detach(&mut self, id: u64) -> Option<Element> {
        if self.root.id == id {
            return None;
        }
        fn take(children: &mut Vec<Element>, id: u64) -> Option<Element> {
            if let Some(pos) = children.iter().position(|c| c.id == id) {
                return Some(children.remove(pos));
            }
            for c in children.iter_mut() {
                if let Some(found) = take(&mut c.children, id) {
                    return Some(found);
                }
            }
            None
        }
        take(&mut self.root.children, id)
    }

    pub fn remove(&mut self, id: u64) -> CoreResult<()> {
        if self.detach(id).is_some() {
            Ok(())
        } else {
            Err(err(format!("ui remove: element {id} not found")))
        }
    }

    pub fn set(&mut self, id: u64, prop: &str, value: UiValue, now_ms: u64) -> CoreResult<()> {
        let el = self.root.find_mut(id).ok_or_else(|| err(format!("ui set: element {id} not found")))?;
        let trans = el.spec.transition_ms;
        let easing = el.spec.easing;
        match prop {
            "x" | "y" | "width" | "height" | "radius" | "opacity" | "textSize" | "imageOpacity" => {
                let num = match value {
                    UiValue::Num(n) => n,
                    _ => return Err(err(format!("ui set: '{prop}' expects a number"))),
                };
                let ap = match prop {
                    "x" => AnimProp::X,
                    "y" => AnimProp::Y,
                    "width" => AnimProp::Width,
                    "height" => AnimProp::Height,
                    "radius" => AnimProp::Radius,
                    "opacity" => AnimProp::Opacity,
                    "textSize" => AnimProp::TextSize,
                    _ => AnimProp::ImageOpacity,
                };
                el.transition_from(ap, num, trans, easing, now_ms);
            }
            "fill" | "hoverFill" => {
                let col = match value {
                    UiValue::Color(c) => c,
                    _ => return Err(err(format!("ui set: '{prop}' expects a color"))),
                };
                if prop == "fill" {
                    el.spec.fill = Some(col);
                    if !el.hover {
                        el.animate_color(col, trans, easing, now_ms);
                    }
                } else {
                    el.spec.hover_fill = Some(col);
                }
            }
            "text" => { el.spec.text = expect_text(value, prop)?; }
            "font" => { el.spec.text_opts.font = expect_text(value, prop)?; }
            "locale" => { el.spec.text_opts.locale = expect_text(value, prop)?; }
            "align" => {
                el.spec.text_opts.align = match expect_text(value, prop)?.as_str() {
                    "center" | "centre" => crate::TextAlign::Center,
                    "right" | "end" => crate::TextAlign::Right,
                    _ => crate::TextAlign::Left,
                };
            }
            "valign" => {
                el.spec.text_opts.valign = match expect_text(value, prop)?.as_str() {
                    "center" | "middle" => crate::TextVAlign::Center,
                    "bottom" => crate::TextVAlign::Bottom,
                    _ => crate::TextVAlign::Top,
                };
            }
            "wrap" => { el.spec.text_opts.wrap = expect_bool(value, prop)?; }
            "ellipsis" => { el.spec.text_opts.ellipsis = expect_bool(value, prop)?; }
            "italic" => { el.spec.text_opts.italic = expect_bool(value, prop)?; }
            "weight" => {
                if let UiValue::Num(n) = value { el.spec.text_opts.weight = n.clamp(100.0, 950.0) as u16; }
                else { return Err(err(format!("ui set: '{prop}' expects a number"))); }
            }
            "clip" => { el.spec.clip = expect_bool(value, prop)?; }
            "visible" => { el.spec.visible = expect_bool(value, prop)?; }
            "transitionMs" => {
                if let UiValue::Num(n) = value { el.spec.transition_ms = n.max(0.0) as u32; }
                else { return Err(err(format!("ui set: '{prop}' expects a number"))); }
            }
            "cursor" => { el.spec.cursor = match value { UiValue::Cursor(c) => c, _ => return Err(err("ui set: 'cursor' expects a cursor")) }; }
            "hoverCursor" => { el.spec.hover_cursor = match value { UiValue::Cursor(c) => Some(c), _ => return Err(err("ui set: 'hoverCursor' expects a cursor")) }; }
            "easing" => { el.spec.easing = match value { UiValue::Easing(e) => e, _ => return Err(err("ui set: 'easing' expects an easing")) }; }
            "layout" => { el.spec.layout.direction = match value { UiValue::LayoutDirection(d) => d, _ => return Err(err("ui set: 'layout' expects a direction")) }; }
            "layoutGap" => {
                if let UiValue::Num(n) = value { el.spec.layout.gap = n; }
                else { return Err(err("ui set: 'layoutGap' expects a number")); }
            }
            "layoutPadding" => {
                if let UiValue::Text(t) = value {
                    let nums: Vec<f32> = t.split(',').filter_map(|s| s.trim().parse().ok()).collect();
                    el.spec.layout.padding = match nums.len() {
                        1 => [nums[0]; 4],
                        2 => [nums[0], nums[1], nums[0], nums[1]],
                        3 => [nums[0], nums[1], nums[2], nums[1]],
                        4 => [nums[0], nums[1], nums[2], nums[3]],
                        _ => return Err(err("ui set: 'layoutPadding' expects 1-4 numbers")),
                    };
                } else { return Err(err("ui set: 'layoutPadding' expects a string")); }
            }
            "layoutAlign" => { el.spec.layout.align = match value { UiValue::LayoutAlign(a) => a, _ => return Err(err("ui set: 'layoutAlign' expects an align")) }; }
            "layoutJustify" => { el.spec.layout.justify = match value { UiValue::LayoutJustify(j) => j, _ => return Err(err("ui set: 'layoutJustify' expects a justify")) }; }
            "layoutClip" => { el.spec.layout.clip = expect_bool(value, prop)?; }
            "image" => { el.spec.image = Some(PathBuf::from(expect_text(value, prop)?)); }
            _ => return Err(err(format!("ui set: unknown property '{prop}'"))),
        }
        Ok(())
    }

    pub fn animate(&mut self, id: u64, prop: &str, to: UiValue, duration_ms: u32, easing: Easing, now_ms: u64) -> CoreResult<()> {
        let el = self.root.find_mut(id).ok_or_else(|| err(format!("ui animate: element {id} not found")))?;
        let ap = match prop {
            "x" => AnimProp::X, "y" => AnimProp::Y,
            "width" => AnimProp::Width, "height" => AnimProp::Height,
            "radius" => AnimProp::Radius, "opacity" => AnimProp::Opacity,
            "textSize" => AnimProp::TextSize, "imageOpacity" => AnimProp::ImageOpacity,
            _ => return Err(err(format!("ui animate: unsupported property '{prop}'"))),
        };
        let num = match to { UiValue::Num(n) => n, _ => return Err(err("ui animate: target must be a number")) };
        el.transition_from(ap, num, duration_ms, easing, now_ms);
        Ok(())
    }

    pub fn step(&mut self, now_ms: u64) -> bool {
        self.root.step(now_ms)
    }

    /// Hit-test and update hover flags; returns (element under cursor, cursor style).
    pub fn hover(&mut self, x: f32, y: f32, win_w: f32, win_h: f32, now_ms: u64) -> (Option<u64>, CursorStyle) {
        self.root.layout(0.0, 0.0, win_w, win_h);
        let found = self.root.hit_test(x, y, (-1e9, -1e9, 1e9, 1e9));
        let trans = self.root.spec.transition_ms;
        let easing = self.root.spec.easing;
        Self::apply_hover(&mut self.root, found, now_ms, trans, easing);
        let cursor = found
            .and_then(|id| self.root.find(id))
            .map(|el| {
                let want = if el.hover { el.spec.hover_cursor.as_ref().unwrap_or(&el.spec.cursor) } else { &el.spec.cursor };
                want.clone()
            })
            .unwrap_or(CursorStyle::Default);
        (found, cursor)
    }

    fn apply_hover(node: &mut Element, found: Option<u64>, now_ms: u64, _trans: u32, easing: Easing) {
        let now_hover = found == Some(node.id);
        if now_hover != node.hover {
            node.hover = now_hover;
            let target = if now_hover {
                node.spec.hover_fill.or(node.spec.fill)
            } else {
                node.spec.fill
            };
            if let Some(c) = target {
                node.animate_color(c, node.spec.transition_ms, easing, now_ms);
            }
        }
        for child in &mut node.children {
            Self::apply_hover(child, found, now_ms, _trans, easing);
        }
    }

    pub fn render(
        &mut self,
        formats: &mut HashMap<(String, u32, u16, bool, String, u8), IDWriteTextFormat>,
        images: &mut HashMap<PathBuf, ID2D1Bitmap>,
        target: &ID2D1RenderTarget,
        w: f32,
        h: f32,
    ) {
        self.root.spec.width = w;
        self.root.spec.height = h;
        self.root.layout(0.0, 0.0, w, h);
        self.root.render(formats, images, target, (0.0, 0.0, w, h));
    }
}

fn ease(kind: Easing, t: f32) -> f32 {
    match kind {
        Easing::Linear => t,
        Easing::EaseOut => 1.0 - (1.0 - t).powi(3),
        Easing::EaseInOut => t * t * (3.0 - 2.0 * t),
    }
}

fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).clamp(0.0, 255.0) as u8;
    Color::new(l(a.r, b.r), l(a.g, b.g), l(a.b, b.b), l(a.a, b.a))
}

fn expect_text(v: UiValue, prop: &str) -> CoreResult<String> {
    match v {
        UiValue::Text(s) => Ok(s),
        _ => Err(err(format!("ui set: '{prop}' expects text"))),
    }
}

fn expect_bool(v: UiValue, prop: &str) -> CoreResult<bool> {
    match v {
        UiValue::Bool(b) => Ok(b),
        _ => Err(err(format!("ui set: '{prop}' expects a boolean"))),
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
