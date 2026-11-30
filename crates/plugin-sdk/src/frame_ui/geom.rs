//! 帧内几何：面本地逻辑像素矩形与裁剪求交。

use atelyx_plugin_protocol::paint::PaintRect;

/// 面本地矩形（左上原点）。自绘闭包用它取控件区域并登记子区命中。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn is_empty(&self) -> bool {
        self.w <= 0.0 || self.h <= 0.0
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x <= self.right() && y >= self.y && y <= self.bottom()
    }

    /// 交集；不相交时返回空矩形（宽或高为 0）。
    pub fn intersect(&self, other: Rect) -> Rect {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        Rect::new(x, y, (right - x).max(0.0), (bottom - y).max(0.0))
    }

    /// 协议侧的同形矩形（图片指令的裁剪区用）。
    pub fn to_paint(&self) -> PaintRect {
        PaintRect { x: self.x, y: self.y, w: self.w, h: self.h }
    }
}
