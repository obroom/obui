//! 画单行文字的快路径。`DrawTextW` 每次都重新量一遍、找一遍省略号的位置, 实测比直接 `ExtTextOutW` 慢一倍;
//! 这里把量过的宽度记下来, 放得下的直接画。放不下 (要省略号)、要折行、带控制字符的还是交给 `DrawTextW`。
//! 两条路画出来一个像素不差 (测试 `fast_text_matches_drawtext`)。

use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use windows::Win32::Foundation::{RECT, SIZE};
use windows::Win32::Graphics::Gdi::*;
use windows::core::PCWSTR;

#[derive(Default)]
struct Cache {
    /// 这一张画用到的字体: 句柄 → (字体本身的特征, 行高)。句柄删了会被别的字体重用, 所以每画一张都重新认
    fonts: Vec<(isize, u64, i32)>,
    heights: HashMap<u64, i32>,
    /// (字体特征, 文字) → 宽
    widths: HashMap<u64, i32>,
    buf: Vec<u16>,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

impl Cache {
    /// `dc` 里已经选着这个字体
    fn font(&mut self, dc: HDC, font: HFONT) -> (u64, i32) {
        if let Some(f) = self.fonts.iter().find(|f| f.0 == font.0 as isize) {
            return (f.1, f.2);
        }
        let mut lf = LOGFONTW::default();
        unsafe { GetObjectW(font.into(), size_of::<LOGFONTW>() as i32, Some((&raw mut lf).cast())) };
        let mut k = DefaultHasher::new();
        (lf.lfHeight, lf.lfWidth, lf.lfEscapement, lf.lfWeight, lf.lfItalic, lf.lfCharSet.0, lf.lfQuality.0, lf.lfPitchAndFamily).hash(&mut k);
        let n = lf.lfFaceName.iter().position(|c| *c == 0).unwrap_or(lf.lfFaceName.len());
        lf.lfFaceName[..n].hash(&mut k);
        let key = k.finish();
        let th = *self.heights.entry(key).or_insert_with(|| unsafe {
            let mut tm = TEXTMETRICW::default();
            let _ = GetTextMetricsW(dc, &mut tm);
            tm.tmHeight
        });
        self.fonts.push((font.0 as isize, key, th));
        (key, th)
    }

    /// `buf` 里那段字多宽
    fn width(&mut self, dc: HDC, key: u64) -> i32 {
        let Cache { widths, buf, .. } = self;
        let mut k = DefaultHasher::new();
        (key, &buf[..]).hash(&mut k);
        if widths.len() > 50_000 {
            widths.clear(); // 表格里翻几万条也不会一直涨
        }
        *widths.entry(k.finish()).or_insert_with(|| unsafe {
            let mut size = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, buf, &mut size);
            size.cx
        })
    }
}

/// 开始画一张: 上一张认过的字体句柄不能再信
pub(crate) fn begin() {
    CACHE.with(|c| {
        if let Ok(mut c) = c.try_borrow_mut() {
            c.fonts.clear();
        }
    })
}

const SINGLE: u32 = DT_SINGLELINE.0 | DT_VCENTER.0 | DT_NOPREFIX.0;
const KNOWN: u32 = SINGLE | DT_RIGHT.0 | DT_CENTER.0 | DT_END_ELLIPSIS.0;

/// 往 `dc` 上画一条文字 (`font` 已经选进去, 颜色已经设好); 样子跟 `DrawTextW(dc, s, rc, fmt)` 一样
pub(crate) fn draw(dc: HDC, font: HFONT, rc: &RECT, s: &str, fmt: DRAW_TEXT_FORMAT) {
    CACHE.with(|c| {
        let Ok(mut c) = c.try_borrow_mut() else { return };
        let c = &mut *c;
        c.buf.clear();
        c.buf.extend(s.encode_utf16());
        if c.buf.is_empty() {
            return; // DrawTextW 收空的会去读一个假地址
        }
        if fmt.0 & SINGLE == SINGLE && fmt.0 & !KNOWN == 0 && c.buf.iter().all(|&ch| ch >= 0x20) {
            let (key, th) = c.font(dc, font);
            let w = c.width(dc, key);
            let room = rc.right - rc.left;
            if w <= room || fmt.0 & DT_END_ELLIPSIS.0 == 0 {
                let x = if fmt.0 & DT_RIGHT.0 != 0 {
                    rc.right - w
                } else if fmt.0 & DT_CENTER.0 != 0 {
                    rc.left + (room - w) / 2
                } else {
                    rc.left
                };
                let y = rc.top + (rc.bottom - rc.top - th) / 2;
                unsafe {
                    let _ = ExtTextOutW(dc, x, y, ETO_CLIPPED, Some(rc), PCWSTR(c.buf.as_ptr()), c.buf.len() as u32, None);
                }
                return;
            }
        }
        let mut r = *rc;
        unsafe { DrawTextW(dc, &mut c.buf, &mut r, fmt) };
    })
}
