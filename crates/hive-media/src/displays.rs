use crate::DisplayInfo;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Dxgi::*;

#[derive(Clone, Debug)]
pub struct Display {
    pub id: u32,
    pub name: String,
    pub device: String,
    pub rect: RECT,
    pub main: bool,
    pub vendor: u32,
    pub adapter: String,
    pub virt: bool,
}

impl Display {
    pub fn width(&self) -> u32 {
        (self.rect.right - self.rect.left).max(0) as u32
    }

    pub fn height(&self) -> u32 {
        (self.rect.bottom - self.rect.top).max(0) as u32
    }
}

fn wide(s: &[u16]) -> String {
    let length = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..length])
}

pub fn all() -> Vec<Display> {
    let mut displays = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return displays;
        };
        for adapter_index in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(adapter_index) else {
                break;
            };
            let Ok(adapter_desc) = adapter.GetDesc1() else {
                continue;
            };
            if adapter_desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            let adapter_name = wide(&adapter_desc.Description);
            let adapter_vendor = adapter_desc.VendorId;
            for output_index in 0.. {
                let Ok(output) = adapter.EnumOutputs(output_index) else {
                    break;
                };
                let Ok(desc) = output.GetDesc() else {
                    continue;
                };
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let device = wide(&desc.DeviceName);
                let digits: String = device
                    .chars()
                    .rev()
                    .take_while(|character| character.is_ascii_digit())
                    .collect();
                let id = digits
                    .chars()
                    .rev()
                    .collect::<String>()
                    .parse()
                    .unwrap_or(displays.len() as u32 + 1);
                let rect = desc.DesktopCoordinates;
                displays.push(Display {
                    id,
                    name: format!("显示器 {id}"),
                    device,
                    main: rect.left == 0 && rect.top == 0,
                    vendor: adapter_vendor,
                    adapter: adapter_name.clone(),
                    virt: false,
                    rect,
                });
            }
        }
    }
    displays.sort_by_key(|display| display.id);
    displays
}

pub fn infos(displays: &[Display]) -> Vec<DisplayInfo> {
    displays
        .iter()
        .map(|display| DisplayInfo {
            id: display.id,
            width: display.width().min(u16::MAX as u32) as u16,
            height: display.height().min(u16::MAX as u32) as u16,
            main: display.main,
            name: display.name.clone(),
        })
        .collect()
}

pub fn choose(displays: &[Display], id: u32) -> Option<Display> {
    displays
        .iter()
        .find(|display| display.id == id)
        .or_else(|| displays.iter().find(|display| display.main))
        .or_else(|| displays.first())
        .cloned()
}

pub fn open(display: &Display) -> Option<(IDXGIAdapter1, IDXGIOutput1)> {
    unsafe {
        let factory = CreateDXGIFactory1::<IDXGIFactory1>().ok()?;
        for adapter_index in 0.. {
            let adapter = factory.EnumAdapters1(adapter_index).ok()?;
            for output_index in 0.. {
                let Ok(output) = adapter.EnumOutputs(output_index) else {
                    break;
                };
                let Ok(desc) = output.GetDesc() else {
                    continue;
                };
                if wide(&desc.DeviceName) == display.device {
                    return Some((adapter, windows::core::Interface::cast(&output).ok()?));
                }
            }
        }
        None
    }
}
