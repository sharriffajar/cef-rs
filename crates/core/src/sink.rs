use crate::error::RenderResult;

/// Synchronous frame consumer; implementations must copy or encode `bgra` before returning.
pub trait FrameSink: Send {
    fn write_frame(
        &mut self,
        frame_index: u32,
        bgra: &[u8],
        width: u32,
        height: u32,
    ) -> RenderResult<()>;
    fn finish(self: Box<Self>) -> RenderResult<()>;
    fn abort(self: Box<Self>);
}
