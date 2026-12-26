//! 圆角块直接算进像素里。以前交给 Direct2D 的软件渲染, 它每画一块都要建一次设备上下文、等自己的工作线程,
//! 一页几十个圆角块要十几毫秒, 还把 d2d1 / d3d11 整个拉进进程; 这里一页不到一毫秒。
//! 抗锯齿: 每个像素按「中心离边界多远」算盖住多少, 边在整数坐标上时正好是整像素, 跟原来一个样子。

use windows::Win32::Foundation::{COLORREF, RECT};

/// 像素是 0x00RRGGBB, COLORREF 是 0x00BBGGRR
pub fn rgb(c: COLORREF) -> u32 {
    ((c.0 & 0xFF) << 16) | (c.0 & 0xFF00) | ((c.0 >> 16) & 0xFF)
}

/// 盖住 a/256
fn mix(d: u32, s: u32, a: u32) -> u32 {
    let rb = (((d & 0xFF00FF) * (256 - a) + (s & 0xFF00FF) * a) >> 8) & 0xFF00FF;
    let g = (((d & 0x00FF00) * (256 - a) + (s & 0x00FF00) * a) >> 8) & 0x00FF00;
    rb | g
}

fn put(row: &mut [u32], x: i32, col: u32, a: u32) {
    if a >= 256 { row[x as usize] = col } else if a > 0 { row[x as usize] = mix(row[x as usize], col, a) }
}

/// 一块圆角矩形。`px` 一行 `w` 个像素; 只动 `clip` 里的。`line` = 只画这么粗的一圈 (压在边界里面), 没有 = 填满。
/// 圆角比半边还大时横竖各自封顶 (成了椭圆角), 跟 Direct2D 的规矩一样
pub fn round(px: &mut [u32], w: i32, clip: &RECT, rc: &RECT, r: f32, color: COLORREF, line: Option<f32>) {
    let h = (px.len() / w.max(1) as usize) as i32;
    let (x0, y0) = (rc.left.max(clip.left).max(0), rc.top.max(clip.top).max(0));
    let (x1, y1) = (rc.right.min(clip.right).min(w), rc.bottom.min(clip.bottom).min(h));
    if x1 <= x0 || y1 <= y0 { return; }
    let col = rgb(color);
    // 描边: 线的正中是往里缩半个线宽的那一圈 (圆角不变), 两边各半个线宽
    let inset = line.map_or(0.0, |t| t / 2.0);
    let (bx, by) = ((rc.right - rc.left) as f32 / 2.0 - inset, (rc.bottom - rc.top) as f32 / 2.0 - inset);
    if bx <= 0.0 || by <= 0.0 { return; }
    let (rx, ry) = (r.min(bx).max(0.0), r.min(by).max(0.0));
    let (cx, cy) = ((rc.left + rc.right) as f32 / 2.0, (rc.top + rc.bottom) as f32 / 2.0);
    // 离边界多远 (里面是负的) → 盖住 256 分之几
    let cover = |d: f32| -> u32 {
        let c = match line {
            None => 0.5 - d,
            Some(t) => (0.5 + t / 2.0 - d.abs()).min(t),
        };
        (c.clamp(0.0, 1.0) * 256.0) as u32
    };
    for y in y0..y1 {
        let ay = (y as f32 + 0.5 - cy).abs();
        let qy = ay - (by - ry);
        let row = &mut px[(y * w) as usize..((y + 1) * w) as usize];
        let at = |x: i32| -> u32 {
            let ax = (x as f32 + 0.5 - cx).abs();
            let qx = ax - (bx - rx);
            cover(if qx <= 0.0 || qy <= 0.0 {
                (ax - bx).max(ay - by) // 不在角上: 离最近的那条直边
            } else if rx == ry {
                (qx * qx + qy * qy).sqrt() - rx
            } else {
                // 椭圆角: 按坡度折算成距离, 贴着边界的那一两个像素够准
                let (ux, uy) = (qx / rx, qy / ry);
                let f = (ux * ux + uy * uy).sqrt();
                (f - 1.0) * f / ((ux / rx).powi(2) + (uy / ry).powi(2)).sqrt()
            })
        };
        // 两头要一个个像素算的宽度: 角上那几行是整个圆角, 别的行只有贴边的一两个; 中间一段整行一个值
        let side = if qy > 0.0 { (rx + inset).ceil() as i32 + 1 } else { (inset * 2.0).ceil() as i32 + 1 };
        let (mid0, mid1) = ((rc.left + side).clamp(x0, x1), (rc.right - side).clamp(x0, x1));
        if mid1 > mid0 {
            for x in x0..mid0 { put(row, x, col, at(x)); }
            let a = cover(ay - by);
            if a >= 256 { row[mid0 as usize..mid1 as usize].fill(col) } else if a > 0 { for x in mid0..mid1 { put(row, x, col, a); } }
            for x in mid1..x1 { put(row, x, col, at(x)); }
        } else {
            for x in x0..x1 { put(row, x, col, at(x)); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas(w: i32, h: i32) -> Vec<u32> { vec![0xFFFFFF; (w * h) as usize] }
    const ALL: RECT = RECT { left: 0, top: 0, right: 1000, bottom: 1000 };

    #[test]
    fn square_corners_fill_whole_pixels() {
        let mut px = canvas(8, 8);
        round(&mut px, 8, &ALL, &RECT { left: 2, top: 2, right: 6, bottom: 5 }, 0.0, COLORREF(0), None);
        for y in 0..8 {
            for x in 0..8 {
                let inside = (2..6).contains(&x) && (2..5).contains(&y);
                assert_eq!(px[y * 8 + x], if inside { 0 } else { 0xFFFFFF }, "{x},{y}");
            }
        }
    }

    #[test]
    fn rounded_corner_is_cut_and_smoothed() {
        let mut px = canvas(40, 40);
        round(&mut px, 40, &ALL, &RECT { left: 0, top: 0, right: 40, bottom: 40 }, 10.0, COLORREF(0), None);
        assert_eq!(px[0], 0xFFFFFF); // 角尖上没有
        assert_eq!(px[20 * 40 + 20], 0); // 中间填满
        assert_eq!(px[20], 0); // 上边中间是整像素
        let edge = px[2 * 40 + 3] & 0xFF; // 弧上的像素是半透的
        assert!(edge > 0 && edge < 255, "{edge}");
        // 四个角对称
        assert_eq!(px[2 * 40 + 3], px[2 * 40 + 36]);
        assert_eq!(px[2 * 40 + 3], px[37 * 40 + 3]);
    }

    #[test]
    fn one_pixel_line_is_one_pixel() {
        let mut px = canvas(20, 20);
        round(&mut px, 20, &ALL, &RECT { left: 2, top: 2, right: 18, bottom: 18 }, 0.0, COLORREF(0), Some(1.0));
        assert_eq!(px[2 * 20 + 10], 0); // 上边那一行
        assert_eq!(px[3 * 20 + 10], 0xFFFFFF); // 下一行就没有了
        assert_eq!(px[10 * 20 + 2], 0); // 左边那一列
        assert_eq!(px[10 * 20 + 3], 0xFFFFFF);
        assert_eq!(px[10 * 20 + 17], 0);
        assert_eq!(px[1 * 20 + 10], 0xFFFFFF); // 框外
    }

    #[test]
    fn stays_inside_the_clip() {
        let mut px = canvas(10, 10);
        round(&mut px, 10, &RECT { left: 3, top: 3, right: 5, bottom: 5 }, &RECT { left: -5, top: -5, right: 50, bottom: 50 }, 2.0, COLORREF(0), None);
        assert_eq!(px.iter().filter(|p| **p == 0).count(), 4);
    }

    #[test]
    fn oval_corners_when_the_radius_is_too_big() {
        // 100×20 的块给了 30 的圆角: 横着还是 30, 竖着封顶到 10
        let mut px = canvas(100, 20);
        round(&mut px, 100, &ALL, &RECT { left: 0, top: 0, right: 100, bottom: 20 }, 30.0, COLORREF(0), None);
        assert_eq!(px[10 * 100 + 1], 0); // 左边中间那一行到头
        assert_eq!(px[0], 0xFFFFFF);
        assert_eq!(px[2 * 100 + 4], 0xFFFFFF); // 圆角 10 的话这里已经在里面了
        assert_eq!(px[50], 0);
    }

    #[test]
    fn colour_order() {
        assert_eq!(rgb(COLORREF(0x0000FF)), 0xFF0000); // COLORREF 的红在低位
        assert_eq!(mix(0x000000, 0xFFFFFF, 128), 0x7F7F7F);
    }
}
