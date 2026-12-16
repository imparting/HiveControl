use std::fmt;

#[derive(Debug, Clone)]
pub struct ForViewer(pub String);

impl fmt::Display for ForViewer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ForViewer {}

pub fn err(text: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ForViewer(text.into()))
}

pub fn no_gpu(adapter: &str, error: &anyhow::Error) -> anyhow::Error {
    err(format!("显示适配器 {adapter} 无法创建视频设备：{error:#}"))
}

pub fn duplication(error: windows::core::Error) -> anyhow::Error {
    err(format!("无法开始桌面复制：{error}"))
}

pub const NO_ENCODER: &str = "没有可用的 H.264/HEVC 编码器";

pub fn encoders_failed(errors: &str) -> anyhow::Error {
    err(format!("硬件编码器不可用：{errors}"))
}
