//! 卡片式自绘界面 (Win11 设置那个样子): 左边导航, 右边一张张圆角卡片 `[标签 + 灰字说明 | 控件]`。
//! 从 ObCommander 的设置窗口抽出来, obcmd 和 ObCleaner 共用。
//!
//! 用法: 每次重画先排版出一张 [`Frame`] (圆角块 / 文字 / 图标 + 可点区域), 再交给 [`render`] 画
//! (窗口自己留着一张 [`Surface`] 的用 [`paint`], 只重画变了的那一块):
//! 圆角块自己算进像素 (抗锯齿, GDI 的 RoundRect 边缘是锯齿), 文字用 GDI 画在上面, 整张先画进内存位图再贴 (不闪)。
//! 点击 / 悬停按上一次排版的可点区域查 ([`Frame::hit`])。
//! 尺寸全按字高 `th` 算, 不写死像素; 颜色全从 [`Pal`] 来, 换主题跟着变。库里不出界面文案。

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::ID2D1DCRenderTarget;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Controls::{HIMAGELIST, ILD_TRANSPARENT, ImageList_Draw, ImageList_GetIconSize};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::win::*;
use crate::{raster, text};

// ───────────── 配色 ─────────────

/// 卡片界面的几样颜色, 全从程序的配色推出来: 卡片取 (列表底, chrome) 里亮的那个, 窗口底取暗的那个
/// —— 浅色下是灰底白卡片, 深色下是黑底深灰卡片, 跟 Win11 设置一个样子
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pal {
    pub win: COLORREF,
    pub card: COLORREF,
    pub fg: COLORREF,
    pub dim: COLORREF,
    pub line: COLORREF,
    pub field: COLORREF,
    pub hover: COLORREF,
    pub press: COLORREF,
    pub accent: COLORREF,
}

impl Pal {
    /// bg / fg = 列表底和字, chrome / chrome_fg = 工具栏底和字, accent = 强调色 (开关、选中的竖条)
    pub fn new(bg: COLORREF, fg: COLORREF, chrome: COLORREF, chrome_fg: COLORREF, accent: COLORREF) -> Pal {
        let (win, card, fg) = if luminance(bg) >= luminance(chrome) { (chrome, bg, fg) } else { (bg, chrome, chrome_fg) };
        Pal {
            win,
            card,
            fg,
            dim: blend(fg, card, 0.45),
            line: blend(fg, card, 0.86),
            field: blend(fg, card, 0.96),
            hover: blend(fg, win, 0.93),
            press: blend(fg, win, 0.88),
            accent,
        }
    }

    /// 深浅两套内置配色 (没有自己主题系统的程序用): 浅 = Win11 浅灰底白卡片, 深 = 黑底深灰卡片
    pub fn system(dark: bool, accent: COLORREF) -> Pal {
        if dark {
            Pal::new(COLORREF(0x00202020), COLORREF(0x00F0F0F0), COLORREF(0x002B2B2B), COLORREF(0x00F0F0F0), accent)
        } else {
            Pal::new(COLORREF(0x00FFFFFF), COLORREF(0x001A1A1A), COLORREF(0x00F3F3F3), COLORREF(0x001A1A1A), accent)
        }
    }

    pub fn is_dark(&self) -> bool {
        is_dark(self.card)
    }
}

// ───────────── 字体 ─────────────

/// 系统消息字体换个字号 / 粗细。pt10 = 十分之一磅 (105 = 10.5pt)
pub fn msg_font(pt10: i32, weight: i32) -> HFONT {
    unsafe {
        let mut ncm = NONCLIENTMETRICSW { cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
        let _ = SystemParametersInfoW(SPI_GETNONCLIENTMETRICS, ncm.cbSize, Some(&mut ncm as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
        let mut lf = ncm.lfMessageFont;
        let dpi = windows::Win32::UI::HiDpi::GetDpiForSystem() as i32;
        lf.lfHeight = -(pt10 * dpi / 720);
        lf.lfWeight = weight;
        CreateFontIndirectW(&lf)
    }
}

/// 卡片界面用的一套字体。th / sth = 正文 / 说明的字高: 所有尺寸按它们算
pub struct Fonts {
    pub body: HFONT,
    pub small: HFONT,
    pub strong: HFONT,
    pub title: HFONT,
    pub icon: HFONT,
    pub icon_small: HFONT,
    pub th: i32,
    pub sth: i32,
}

impl Fonts {
    pub fn new() -> Fonts {
        let body = msg_font(105, 400);
        let th = text_height(body);
        let small = msg_font(90, 400);
        Fonts {
            body,
            small,
            strong: msg_font(105, 600),
            title: msg_font(200, 600),
            icon: icon_font(th * 4 / 5),
            icon_small: icon_font(th * 2 / 3),
            th,
            sth: text_height(small),
        }
    }
}

impl Default for Fonts {
    fn default() -> Self {
        Fonts::new()
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for f in [self.body, self.small, self.strong, self.title, self.icon, self.icon_small] {
            unsafe {
                let _ = DeleteObject(f.into());
            }
        }
    }
}

// ───────────── 显示列表 ─────────────

pub enum Op {
    /// 圆角块: 填色 / 描边 (线宽)
    Box { rc: RECT, r: f32, fill: Option<COLORREF>, line: Option<(COLORREF, f32)> },
    Text { rc: RECT, s: String, font: HFONT, col: COLORREF, fmt: DRAW_TEXT_FORMAT },
    /// 图像列表里的一个小图标, 左上角在 (x, y)
    Icon { x: i32, y: i32, list: HIMAGELIST, idx: i32 },
}

/// 一次排版的结果: 要画的东西 + 能点的区域 (按排版顺序, Tab 也按这个顺序走)。
/// A = 程序自己的"点了做什么"; hot / down = 现在悬停 / 按住的那个 (画悬停底色用)
pub struct Frame<A> {
    pub ops: Vec<Op>,
    pub hits: Vec<(RECT, A)>,
    /// 内容总高 (滚动用)
    pub content_h: i32,
    /// 滚动条滑块 (能拖), 没有滚动条 = None
    pub thumb: Option<RECT>,
    pub hot: Option<A>,
    pub down: Option<A>,
}

impl<A: Copy + PartialEq> Frame<A> {
    pub fn new(hot: Option<A>, down: Option<A>) -> Self {
        Frame { ops: Vec::new(), hits: Vec::new(), content_h: 0, thumb: None, hot, down }
    }
    pub fn rbox(&mut self, rc: RECT, r: f32, fill: Option<COLORREF>, line: Option<COLORREF>) {
        self.ops.push(Op::Box { rc, r, fill, line: line.map(|c| (c, 1.0)) });
    }
    pub fn text(&mut self, rc: RECT, s: &str, font: HFONT, col: COLORREF, fmt: DRAW_TEXT_FORMAT) {
        if !s.is_empty() {
            self.ops.push(Op::Text { rc, s: s.to_string(), font, col, fmt });
        }
    }
    /// 图标字体 (Segoe Fluent Icons) 里的一个字, 在 rc 里居中
    pub fn glyph(&mut self, rc: RECT, ch: u16, font: HFONT, col: COLORREF) {
        self.text(rc, &String::from_utf16_lossy(&[ch]), font, col, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }
    pub fn hit(&mut self, rc: RECT, a: A) {
        self.hits.push((rc, a));
    }
    pub fn is_hot(&self, a: A) -> bool {
        self.hot == Some(a)
    }
    /// 按住且鼠标还在它上面
    pub fn is_pressed(&self, a: A) -> bool {
        self.down == Some(a) && self.hot == Some(a)
    }
    /// 按状态挑底色: 按下 > 悬停 > 平时
    pub fn state_fill(&self, a: A, base: Option<COLORREF>, hover: COLORREF, press: COLORREF) -> Option<COLORREF> {
        if self.is_pressed(a) {
            Some(press)
        } else if self.is_hot(a) {
            Some(hover)
        } else {
            base
        }
    }
}

/// 在可点区域表里找 (x, y) 落在哪个上 (后排上去的盖在上面, 所以倒着找)
pub fn hit_at<A: Copy>(hits: &[(RECT, A)], x: i32, y: i32) -> Option<A> {
    hits.iter().rev().find(|(rc, _)| inside(rc, x, y)).map(|(_, a)| *a)
}

pub const LEFT_MID: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_NOPREFIX.0 | DT_END_ELLIPSIS.0);
pub const RIGHT_MID: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_RIGHT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_NOPREFIX.0);
pub const CENTER_MID: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_NOPREFIX.0 | DT_END_ELLIPSIS.0);
/// 多行正文 (自动折行)
pub const WRAP: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_LEFT.0 | DT_WORDBREAK.0 | DT_NOPREFIX.0);

pub fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
    RECT { left: l, top: t, right: r, bottom: b }
}

pub fn inside(rc: &RECT, x: i32, y: i32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

// ───────────── 控件 ─────────────

/// 左边导航的一项: 圆角底 (选中 / 悬停), 选中时左边一根强调色小竖条, 图标 + 名字
#[allow(clippy::too_many_arguments)]
pub fn nav_item<A: Copy + PartialEq>(f: &mut Frame<A>, pal: &Pal, fonts: &Fonts, rc: RECT, icon: u16, label: &str, col: COLORREF, a: A, selected: bool) {
    let th = fonts.th;
    let item_h = rc.bottom - rc.top;
    f.rbox(rc, th as f32 * 0.3, f.state_fill(a, selected.then_some(pal.hover), if selected { pal.press } else { pal.hover }, pal.press), None);
    if selected {
        let ph = th * 9 / 10;
        f.rbox(rect(rc.left + 1, rc.top + (item_h - ph) / 2, rc.left + 4, rc.top + (item_h + ph) / 2), 1.5, Some(pal.accent), None);
    }
    f.glyph(rect(rc.left + th / 2, rc.top, rc.left + th * 2, rc.bottom), icon, fonts.icon, col);
    f.text(rect(rc.left + th * 5 / 2, rc.top, rc.right - th / 3, rc.bottom), label, fonts.body, col, LEFT_MID);
    f.hit(rc, a);
}

/// 普通按钮 (描边圆角, 文字居中)。primary = 强调色底 (一页里最主要的那个动作)。enabled = false 画灰不能点
#[allow(clippy::too_many_arguments)]
pub fn button<A: Copy + PartialEq>(f: &mut Frame<A>, pal: &Pal, fonts: &Fonts, rc: RECT, label: &str, a: A, primary: bool, enabled: bool) {
    let th = fonts.th;
    if !enabled {
        f.rbox(rc, th as f32 * 0.25, Some(pal.card), Some(pal.line));
        f.text(rc, label, fonts.body, pal.line, CENTER_MID);
        return;
    }
    if primary {
        // blend 的 t = 往第二个颜色走多少: 悬停只淡一成 (Win11 强调按钮的做法), 按下两成; 字一直对强调色取反差
        let fill = if f.is_pressed(a) { blend(pal.accent, pal.card, 0.2) } else if f.is_hot(a) { blend(pal.accent, pal.card, 0.1) } else { pal.accent };
        f.rbox(rc, th as f32 * 0.25, Some(fill), None);
        f.text(rc, label, fonts.body, contrast_text(pal.accent), CENTER_MID);
    } else {
        f.rbox(rc, th as f32 * 0.25, f.state_fill(a, Some(pal.card), blend(pal.fg, pal.card, 0.93), blend(pal.fg, pal.card, 0.88)), Some(pal.line));
        f.text(rc, label, fonts.body, pal.fg, CENTER_MID);
    }
    f.hit(rc, a);
}

/// 按钮该多宽: 文字宽 + 左右各一个字高
pub fn button_w(fonts: &Fonts, label: &str) -> i32 {
    text_width(fonts.body, label) + fonts.th * 2
}

/// 输入框类控件 (下拉 / 选色 / 选字体) 的底: 平时 field 色, 悬停 / 按下加深
pub fn field<A: Copy + PartialEq>(f: &mut Frame<A>, pal: &Pal, th: i32, b: RECT, a: A) {
    let fill = if f.is_pressed(a) {
        blend(pal.fg, pal.card, 0.90)
    } else if f.is_hot(a) {
        blend(pal.fg, pal.card, 0.93)
    } else {
        pal.field
    };
    f.rbox(b, th as f32 * 0.25, Some(fill), Some(pal.line));
    f.hit(b, a);
}

/// 开关 (右边缘 right, 竖直居中 cy), 返回轨道的矩形。开 = 强调色底 + 圆点在右, 关 = 描边 + 灰圆点在左, 悬停圆点大一圈。
/// 不进可点区域表: 调用方连旁边的「开 / 关」字一起算一块
#[allow(clippy::too_many_arguments)]
pub fn toggle<A: Copy + PartialEq>(f: &mut Frame<A>, pal: &Pal, th: i32, right: i32, cy: i32, on: bool, a: A) -> RECT {
    let (tw, tht) = (th * 2, th * 21 / 20);
    let track = rect(right - tw, cy - tht / 2, right, cy + tht / 2);
    let hover = f.is_hot(a);
    let knob = tht * if hover { 7 } else { 6 } / 10;
    let dot = |f: &mut Frame<A>, kx: i32, col: COLORREF| f.rbox(rect(kx - knob / 2, cy - knob / 2, kx + knob / 2, cy + knob / 2), knob as f32 / 2.0, Some(col), None);
    if on {
        f.rbox(track, tht as f32 / 2.0, Some(pal.accent), None);
        dot(f, track.right - tht / 2, contrast_text(pal.accent));
    } else {
        f.ops.push(Op::Box { rc: track, r: tht as f32 / 2.0, fill: hover.then_some(pal.field), line: Some((pal.dim, 1.0)) });
        dot(f, track.left + tht / 2, pal.dim);
    }
    track
}

/// 勾选框 (方的, 左上角在 x, 竖直居中 cy), 返回框的矩形。勾上 = 强调色底 + 白勾; 不进可点区域表
pub fn checkbox<A: Copy + PartialEq>(f: &mut Frame<A>, pal: &Pal, fonts: &Fonts, x: i32, cy: i32, on: bool, a: A) -> RECT {
    let th = fonts.th;
    let sz = th * 9 / 10;
    let b = rect(x, cy - sz / 2, x + sz, cy + sz / 2);
    if on {
        f.rbox(b, th as f32 * 0.18, Some(if f.is_hot(a) { blend(pal.accent, pal.card, 0.1) } else { pal.accent }), None);
        f.glyph(b, 0xE73E, fonts.icon_small, contrast_text(pal.accent));
    } else {
        f.ops.push(Op::Box { rc: b, r: th as f32 * 0.18, fill: Some(if f.is_hot(a) { pal.field } else { pal.card }), line: Some((pal.dim, 1.0)) });
    }
    b
}

/// `− 数字 +` 框: 数字那格点了直接输入 (mid); minus / plus 是 None = 到头了, 画灰不能点。
/// 可点区域按 − 数字 + 的顺序进表 (Tab 也按这个顺序走)
#[allow(clippy::too_many_arguments)]
pub fn stepper<A: Copy + PartialEq>(f: &mut Frame<A>, pal: &Pal, fonts: &Fonts, b: RECT, text: &str, minus: Option<A>, plus: Option<A>, mid: A, editing: bool) {
    let th = fonts.th;
    f.rbox(b, th as f32 * 0.25, Some(pal.field), Some(pal.line));
    let bw = th * 3 / 2;
    let step = |f: &mut Frame<A>, a: Option<A>, rr: RECT, glyph: u16| {
        if let Some(a) = a {
            if f.is_hot(a) {
                let inner = rect(rr.left + 3, rr.top + 3, rr.right - 3, rr.bottom - 3);
                let fill = if f.down == Some(a) { pal.press } else { pal.hover };
                f.rbox(inner, th as f32 * 0.2, Some(fill), None);
            }
            f.hit(rr, a);
        }
        f.glyph(rr, glyph, fonts.icon_small, if a.is_some() { pal.fg } else { pal.line });
    };
    step(f, minus, rect(b.left, b.top, b.left + bw, b.bottom), 0xE738);
    let m = rect(b.left + bw, b.top, b.right - bw, b.bottom);
    if !editing {
        f.text(m, text, fonts.body, pal.fg, CENTER_MID);
    }
    f.hit(m, mid);
    step(f, plus, rect(b.right - bw, b.top, b.right, b.bottom), 0xE710);
}

/// 滚动条: 内容比窗口高才有, 细细一条贴右边, 悬停 / 拖动时 (wide) 加粗。滑块的可拖区域记进 f.thumb
pub fn scrollbar<A: Copy + PartialEq>(f: &mut Frame<A>, pal: &Pal, th: i32, cw: i32, ch: i32, scroll: i32, wide: bool) {
    if f.content_h <= ch {
        return;
    }
    let track = ch - th;
    let th_h = (track * ch / f.content_h).max(th * 2);
    let max = f.content_h - ch;
    let ty = th / 2 + (track - th_h) * scroll.clamp(0, max) / max.max(1);
    let bw = if wide { th / 3 } else { th / 6 };
    let rc = rect(cw - th / 2 - bw, ty, cw - th / 2, ty + th_h);
    f.rbox(rc, bw as f32 / 2.0, Some(blend(pal.fg, pal.win, 0.6)), None);
    f.thumb = Some(rect(cw - th, ty, cw, ty + th_h));
}

/// 键盘焦点框 (用过 Tab 才画, 鼠标点的不画, 跟系统控件一样)
pub fn focus_ring<A: Copy + PartialEq>(f: &mut Frame<A>, pal: &Pal, th: i32, focus: A) {
    if let Some((rc, _)) = f.hits.iter().find(|(_, a)| *a == focus) {
        let rc = rect(rc.left - 2, rc.top - 2, rc.right + 2, rc.bottom + 2);
        f.ops.push(Op::Box { rc, r: th as f32 * 0.3, fill: None, line: Some((pal.fg, 2.0)) });
    }
}

/// 弹出菜单: (id, 文字, 能不能点), id 0 = 分隔线; checked = 打勾的那个 id (0 = 不打)。
/// 弹在 anchor (屏幕坐标) 下面, right = 右对齐; 返回点中的 id (0 = 没点)
pub fn popup_menu(hwnd: HWND, anchor: RECT, right: bool, items: &[(usize, &str, bool)], checked: usize) -> usize {
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return 0 };
        for &(id, text, on) in items {
            if id == 0 {
                let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
            } else {
                let mut flags = if on { MF_STRING } else { MF_STRING | MF_GRAYED };
                if id == checked {
                    flags |= MF_CHECKED;
                }
                let _ = AppendMenuW(m, flags, id, &windows::core::HSTRING::from(text));
            }
        }
        let align = if right { TPM_RIGHTALIGN } else { TPM_LEFTALIGN };
        let x = if right { anchor.right } else { anchor.left };
        let sel = TrackPopupMenuEx(m, (TPM_RETURNCMD | TPM_NONOTIFY | align | TPM_TOPALIGN | TPM_NOANIMATION).0, x, anchor.bottom + 2, hwnd, None).0 as usize;
        let _ = DestroyMenu(m);
        sel
    }
}

/// 客户区坐标的矩形 → 屏幕坐标 (弹菜单要)
pub fn to_screen(hwnd: HWND, rc: RECT) -> RECT {
    let mut p = POINT { x: rc.left, y: rc.top };
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut p);
    }
    rect(p.x, p.y, p.x + rc.right - rc.left, p.y + rc.bottom - rc.top)
}

// ───────────── 绘制 ─────────────

/// 能直接读写像素的内存位图 (从上到下, 一个像素 0x00RRGGBB): 圆角块自己算进像素, 文字和图标用 GDI 画在上面。
/// 窗口留一张跟客户区一样大的, 哪块变了就 [`paint`] 哪块, 再贴到窗口上
pub struct Surface {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    w: i32,
    h: i32,
}

impl Surface {
    pub fn new(w: i32, h: i32) -> Option<Surface> {
        if w <= 0 || h <= 0 {
            return None;
        }
        unsafe {
            let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bmp = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
            if bits.is_null() {
                let _ = DeleteObject(bmp.into());
                return None;
            }
            let dc = CreateCompatibleDC(None);
            let old = SelectObject(dc, bmp.into());
            SetBkMode(dc, TRANSPARENT);
            Some(Surface { dc, bmp, old, bits: bits.cast(), w, h })
        }
    }

    pub fn dc(&self) -> HDC {
        self.dc
    }

    pub fn size(&self) -> (i32, i32) {
        (self.w, self.h)
    }

    /// 像素。GDI 画的可能还攒着没落下来, 先让它落
    pub fn pixels(&mut self) -> &mut [u32] {
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(self.bits, (self.w * self.h) as usize)
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

impl Op {
    /// 画出来最多占到哪: 圆角块和文字都不出自己的框, 图标按图像列表里的大小
    pub fn bounds(&self) -> RECT {
        match self {
            Op::Box { rc, .. } | Op::Text { rc, .. } => *rc,
            Op::Icon { x, y, list, .. } => {
                let (mut w, mut h) = (0, 0);
                unsafe {
                    let _ = ImageList_GetIconSize(*list, Some(&mut w), Some(&mut h));
                }
                rect(*x, *y, *x + w, *y + h)
            }
        }
    }
}

/// 把显示列表画进 `s` 的 `clip` 这一块 (坐标就是 `s` 里的坐标): 底色 bg → 圆角块 → 图标 → 文字。
/// 只有一小块变了时把那一小块当 `clip` 传进来: 跟它不沾边的不画, 沾边的只画落在里面的部分
pub fn paint(s: &mut Surface, clip: &RECT, ops: &[Op], bg: COLORREF) {
    let (w, h) = s.size();
    let c = rect(clip.left.max(0), clip.top.max(0), clip.right.min(w), clip.bottom.min(h));
    if c.right <= c.left || c.bottom <= c.top {
        return;
    }
    let touches = |r: &RECT| r.left < c.right && c.left < r.right && r.top < c.bottom && c.top < r.bottom;
    let px = s.pixels();
    let base = raster::rgb(bg);
    for y in c.top..c.bottom {
        px[(y * w + c.left) as usize..(y * w + c.right) as usize].fill(base);
    }
    for op in ops {
        if let Op::Box { rc, r, fill, line } = op
            && touches(rc)
        {
            if let Some(f) = fill {
                raster::round(px, w, &c, rc, *r, *f, None);
            }
            if let Some((col, t)) = line {
                raster::round(px, w, &c, rc, *r, *col, Some(*t));
            }
        }
    }
    let dc = s.dc;
    text::begin();
    unsafe {
        // 出去时字体、颜色、裁剪都还原 (字体留在里面选着的话, 它的主人删不掉它)
        let saved = SaveDC(dc);
        IntersectClipRect(dc, c.left, c.top, c.right, c.bottom);
        for op in ops {
            if let Op::Icon { x, y, list, idx } = op {
                let _ = ImageList_Draw(*list, *idx, dc, *x, *y, ILD_TRANSPARENT);
            }
        }
        for op in ops {
            if let Op::Text { rc, s, font, col, fmt } = op
                && touches(rc)
            {
                SelectObject(dc, (*font).into());
                SetTextColor(dc, *col);
                text::draw(dc, *font, rc, s, *fmt);
            }
        }
        let _ = RestoreDC(dc, saved);
    }
}

/// 把显示列表画到 hdc 的 rc 上 (ops 的坐标从 rc 的左上角算起): 先在内存位图里画好整张再贴上去 (不闪)。
/// `_rt` 以前放 Direct2D 的渲染目标, 现在圆角块自己算 ([`crate::raster`]), 用不着了; 留着只为不动各个程序里的调用
pub fn render(hdc: HDC, rc: &RECT, ops: &[Op], bg: COLORREF, _rt: &mut Option<ID2D1DCRenderTarget>) {
    let (cw, ch) = (rc.right - rc.left, rc.bottom - rc.top);
    let Some(mut s) = Surface::new(cw, ch) else { return };
    paint(&mut s, &rect(0, 0, cw, ch), ops, bg);
    unsafe {
        let _ = BitBlt(hdc, rc.left, rc.top, cw, ch, Some(s.dc), 0, 0, SRCCOPY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pal_picks_lighter_as_card() {
        // 浅色: 列表白底比工具栏亮 → 卡片白, 窗口灰
        let p = Pal::new(COLORREF(0xFFFFFF), COLORREF(0), COLORREF(0xF0F0F0), COLORREF(0), COLORREF(0x3C982B));
        assert_eq!((p.card, p.win), (COLORREF(0xFFFFFF), COLORREF(0xF0F0F0)));
        // 深色: 工具栏比列表亮 → 卡片取工具栏, 字也取工具栏的字
        let d = Pal::new(COLORREF(0x101010), COLORREF(0xEEEEEE), COLORREF(0x2B2B2B), COLORREF(0xDDDDDD), COLORREF(0x3C982B));
        assert_eq!((d.card, d.win, d.fg), (COLORREF(0x2B2B2B), COLORREF(0x101010), COLORREF(0xDDDDDD)));
        assert!(d.is_dark() && !p.is_dark());
    }

    use windows::Win32::Graphics::Direct2D::Common::*;
    use windows::Win32::Graphics::Direct2D::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    fn rgb_only(s: &mut Surface) -> Vec<u32> {
        s.pixels().iter().map(|p| p & 0xFFFFFF).collect()
    }

    /// 以前的画法 (Direct2D 软件渲染), 留着当对照
    fn direct2d(ops: &[Op], w: i32, h: i32, bg: COLORREF) -> Vec<u32> {
        let mut s = Surface::new(w, h).unwrap();
        s.pixels().fill(raster::rgb(bg));
        unsafe {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).unwrap();
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let t = factory.CreateDCRenderTarget(&props).unwrap();
            t.BindDC(s.dc(), &rect(0, 0, w, h)).unwrap();
            t.BeginDraw();
            for op in ops {
                if let Op::Box { rc, r, fill, line } = op {
                    let rr = |inset: f32| D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F { left: rc.left as f32 + inset, top: rc.top as f32 + inset, right: rc.right as f32 - inset, bottom: rc.bottom as f32 - inset },
                        radiusX: *r,
                        radiusY: *r,
                    };
                    let brush = |c: COLORREF| {
                        let col = D2D1_COLOR_F { r: (c.0 & 0xFF) as f32 / 255.0, g: (c.0 >> 8 & 0xFF) as f32 / 255.0, b: (c.0 >> 16 & 0xFF) as f32 / 255.0, a: 1.0 };
                        t.CreateSolidColorBrush(&col, None).unwrap()
                    };
                    if let Some(c) = fill {
                        t.FillRoundedRectangle(&rr(0.0), &brush(*c));
                    }
                    if let Some((c, lw)) = line {
                        t.DrawRoundedRectangle(&rr(lw / 2.0), &brush(*c), *lw, None);
                    }
                }
            }
            t.EndDraw(None, None).unwrap();
        }
        rgb_only(&mut s)
    }

    fn boxes() -> Vec<Op> {
        let b = |l, t, r, bt, rad: f32, fill: Option<u32>, line: Option<(u32, f32)>| Op::Box { rc: rect(l, t, r, bt), r: rad, fill: fill.map(COLORREF), line: line.map(|(c, w)| (COLORREF(c), w)) };
        vec![
            b(10, 10, 190, 60, 8.0, Some(0xFFFFFF), Some((0xC8C8C8, 1.0))),     // 卡片
            b(200, 10, 390, 40, 4.0, Some(0x3C982B), None),                     // 按钮
            b(200, 50, 240, 70, 10.0, Some(0x808080), None),                    // 开关的底 (两头半圆)
            b(203, 53, 217, 67, 7.0, Some(0xFFFFFF), None),                     // 开关的圆点
            b(10, 70, 190, 100, 0.0, Some(0x202020), None),                     // 直角
            b(10, 110, 100, 140, 6.0, None, Some((0x0000CC, 2.0))),             // 粗线 (焦点框)
            b(110, 110, 190, 140, 5.4, None, Some((0x000000, 1.5))),
            b(250, 50, 390, 140, 999.0, Some(0x1E90FF), Some((0x000000, 1.0))), // 圆角比半边还大 → 椭圆
            b(10, 150, 30, 290, 6.0, Some(0xAAAAAA), None),                     // 滚动条那样又细又高的
            b(40, 150, 390, 290, 12.0, Some(0xF3F3F3), Some((0xE0E0E0, 1.0))),
            b(60, 170, 200, 200, 3.0, Some(0x000000), Some((0xFFFFFF, 1.0))),
            b(220, 170, 300, 200, 0.0, None, Some((0x000000, 2.0))),            // 直角粗线
        ]
    }

    #[test]
    fn boxes_match_direct2d() {
        let (w, h, bg) = (400, 300, COLORREF(0xF0F0F0));
        let ops = boxes();
        let old = direct2d(&ops, w, h, bg);
        let mut s = Surface::new(w, h).unwrap();
        paint(&mut s, &rect(0, 0, w, h), &ops, bg);
        let new = rgb_only(&mut s);
        let (mut worst, mut off, mut far) = (0, 0, 0);
        for (a, b) in old.iter().zip(&new) {
            let d = (0..3).map(|i| ((a >> (i * 8) & 0xFF) as i32 - (b >> (i * 8) & 0xFF) as i32).abs()).max().unwrap();
            worst = worst.max(d);
            off += (d > 0) as i32;
            far += (d > 24) as i32;
        }
        println!("boxes vs Direct2D: 差得最多 {worst}, 不一样的像素 {off}, 差 24 以上的 {far} (共 {})", old.len());
        // 直边一个像素不差; 弧上的边缘像素会差一点: Direct2D 把弧拆成折线 (最多往里缩四分之一个像素), 这里按真的圆算
        assert!(worst <= 56 && far <= 160 && off <= 1500, "worst {worst} far {far} off {off}");
    }

    #[test]
    fn fast_text_matches_drawtext() {
        let fonts = Fonts::new();
        let texts = ["设置", "心流工具箱：轻巧、顺手、随心。", "Ctrl+Alt+S", "The flow kit: light, handy, your way.", "剪贴板历史 Clipboard 123", "😀 表情 ✓ →", "a", "  前后有空格  ", "fi ffl AV To WA"];
        let glyphs = ["\u{E713}", "\u{E8BB}"];
        let (w, h) = (760, 70);
        let mut a = Surface::new(w, h).unwrap();
        let mut b = Surface::new(w, h).unwrap();
        let mut n = 0;
        for (font, list) in [(fonts.body, &texts[..]), (fonts.small, &texts[..]), (fonts.strong, &texts[..]), (fonts.title, &texts[..]), (fonts.icon, &glyphs[..])] {
            let th = text_height(font);
            for s in list {
                let tw = text_width(font, s);
                for fmt in [LEFT_MID, RIGHT_MID, CENTER_MID] {
                    for room in [tw - 7, tw - 1, tw, tw + 1, tw + 60] {
                        for tall in [th - 5, th, th + 7, th * 2 + 1] {
                            let rc = rect(20, 8, 20 + room.max(1), 8 + tall);
                            for (sf, fast) in [(&mut a, false), (&mut b, true)] {
                                sf.pixels().fill(0xFFFFFF);
                                unsafe {
                                    let dc = sf.dc();
                                    let old = SelectObject(dc, font.into());
                                    SetTextColor(dc, COLORREF(0x202020));
                                    if fast {
                                        text::begin();
                                        text::draw(dc, font, &rc, s, fmt);
                                    } else {
                                        let mut buf: Vec<u16> = s.encode_utf16().collect();
                                        let mut r = rc;
                                        DrawTextW(dc, &mut buf, &mut r, fmt);
                                    }
                                    SelectObject(dc, old);
                                }
                            }
                            assert!(rgb_only(&mut a) == rgb_only(&mut b), "{s:?} fmt {:#x} 宽 {room} (字宽 {tw}) 高 {tall} (字高 {th})", fmt.0);
                            n += 1;
                        }
                    }
                }
            }
        }
        println!("fast text: {n} 种情况跟 DrawTextW 一个像素不差");
    }

    #[test]
    fn painting_a_part_matches_the_whole() {
        let fonts = Fonts::new();
        let mut ops = boxes();
        ops.push(Op::Text { rc: rect(20, 14, 380, 44), s: "只重画一小块 partial repaint".into(), font: fonts.body, col: COLORREF(0x202020), fmt: LEFT_MID });
        ops.push(Op::Text { rc: rect(50, 160, 380, 280), s: "折行的说明文字, 写得长一点好让它折成好几行。The quick brown fox jumps over the lazy dog, again and again.".into(), font: fonts.small, col: COLORREF(0x5C5C5C), fmt: WRAP });
        let (w, h, bg) = (400, 300, COLORREF(0xF0F0F0));
        let mut whole = Surface::new(w, h).unwrap();
        paint(&mut whole, &rect(0, 0, w, h), &ops, bg);
        let whole = rgb_only(&mut whole);
        for clip in [rect(37, 13, 141, 47), rect(180, 30, 260, 180), rect(-20, 250, 500, 400), rect(60, 165, 61, 166)] {
            let mut part = Surface::new(w, h).unwrap();
            part.pixels().fill(0x123456);
            paint(&mut part, &clip, &ops, bg);
            let part = rgb_only(&mut part);
            for y in 0..h {
                for x in 0..w {
                    let i = (y * w + x) as usize;
                    let want = if inside(&clip, x, y) { whole[i] } else { 0x123456 };
                    assert_eq!(part[i], want, "clip {clip:?} 像素 {x},{y}");
                }
            }
        }
    }

    #[test]
    fn hit_prefers_last_pushed() {
        let hits = [(rect(0, 0, 10, 10), 1), (rect(5, 5, 8, 8), 2)];
        assert_eq!(hit_at(&hits, 6, 6), Some(2));
        assert_eq!(hit_at(&hits, 1, 1), Some(1));
        assert_eq!(hit_at(&hits, 10, 10), None); // 右下边缘不算
    }
}
