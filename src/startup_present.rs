use wgpu::rwh::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{E_FAIL, E_HANDLE, HWND, S_OK};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11_USAGE_DEFAULT,
    D3D11_VIEWPORT, D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MWA_NO_ALT_ENTER, DXGI_MWA_NO_WINDOW_CHANGES, DXGI_PRESENT, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1,
};
use windows::core::{BOOL, Error, Interface, Result};
use winit::window::Window;

use crate::renderer::Globals;
use crate::startup_bg_dxbc;

fn hwnd(window: &Window) -> Result<HWND> {
    let handle = window.window_handle().map_err(|_| Error::from_hresult(E_HANDLE))?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return Err(E_HANDLE.into());
    };
    Ok(HWND(handle.hwnd.get() as *mut _))
}

/// A cloaked window is shown as far as the system is concerned (presents land, focus works),
/// but DWM does not compose it: it appears with its first frame instead of a white client area.
pub fn set_cloaked(window: &Window, cloaked: bool) -> Result<()> {
    let value = BOOL::from(cloaked);
    unsafe {
        DwmSetWindowAttribute(
            hwnd(window)?,
            DWMWA_CLOAK,
            std::ptr::from_ref(&value).cast(),
            size_of::<BOOL>() as u32,
        )
    }
}

/// D3D11 backdrop (fs_bg) shown while the DX12 renderer boots. Window thread only.
pub struct StartupPresent {
    rtv: Option<ID3D11RenderTargetView>,
    swap_chain: Option<IDXGISwapChain1>,
    size: (u32, u32),
    presented: bool,
    globals: ID3D11Buffer,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
}

impl StartupPresent {
    pub fn new(window: &Window) -> Result<Self> {
        let hwnd = hwnd(window)?;
        // The HWND outlives the presenter: it is retired before the DX12 surface is configured.
        unsafe {
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device: ID3D11Device = device.ok_or(E_FAIL)?;
            let context = context.ok_or(E_FAIL)?;

            let mut vs = None;
            device.CreateVertexShader(startup_bg_dxbc::VS, None, Some(&mut vs))?;
            let mut ps = None;
            device.CreatePixelShader(startup_bg_dxbc::PS, None, Some(&mut ps))?;
            let mut globals = None;
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: size_of::<Globals>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            device.CreateBuffer(&desc, None, Some(&mut globals))?;

            let factory: IDXGIFactory2 = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                ..Default::default()
            };
            let swap_chain = factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)?;
            let created = swap_chain.GetDesc1()?;
            let presenter = Self {
                rtv: None,
                swap_chain: Some(swap_chain),
                size: (created.Width, created.Height),
                presented: false,
                globals: globals.ok_or(E_FAIL)?,
                vs: vs.ok_or(E_FAIL)?,
                ps: ps.ok_or(E_FAIL)?,
                context,
                device,
            };
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER | DXGI_MWA_NO_WINDOW_CHANGES)?;
            crate::log_line("d3d11 ready");
            Ok(presenter)
        }
    }

    pub fn size(&self) -> (f32, f32) {
        (self.size.0 as f32, self.size.1 as f32)
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        let Some(swap_chain) = &self.swap_chain else {
            return Ok(());
        };
        if width == 0 || height == 0 || (width, height) == self.size {
            return Ok(());
        }
        self.rtv = None;
        unsafe { swap_chain.ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))? };
        self.size = (width, height);
        Ok(())
    }

    pub fn draw(&mut self, window: &Window, globals: &Globals) -> Result<()> {
        let Some(swap_chain) = &self.swap_chain else {
            return Ok(());
        };
        unsafe {
            if self.rtv.is_none() {
                let buffer: ID3D11Texture2D = swap_chain.GetBuffer(0)?;
                self.device.CreateRenderTargetView(&buffer, None, Some(&mut self.rtv))?;
            }
            let viewport = D3D11_VIEWPORT {
                Width: self.size.0 as f32,
                Height: self.size.1 as f32,
                MaxDepth: 1.0,
                ..Default::default()
            };
            let context = &self.context;
            context.UpdateSubresource(&self.globals, 0, None, std::ptr::from_ref(globals).cast(), 0, 0);
            context.OMSetRenderTargets(Some(std::slice::from_ref(&self.rtv)), None);
            context.RSSetViewports(Some(&[viewport]));
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vs, None);
            context.PSSetShader(&self.ps, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.globals.clone())]));
            context.Draw(3, 0);
            window.pre_present_notify();
            let status = swap_chain.Present(1, DXGI_PRESENT(0));
            status.ok()?;
            if status == S_OK && !std::mem::replace(&mut self.presented, true) {
                crate::log_line("d3d11 first present");
            }
        }
        Ok(())
    }

    /// Frees the HWND for DX12 now; the device and context are released on a worker.
    pub fn retire(mut self) {
        self.detach();
        let _ = std::thread::Builder::new().name("d3d11 cleanup".into()).spawn(move || drop(self));
    }

    fn detach(&mut self) {
        self.rtv = None;
        if let Some(swap_chain) = self.swap_chain.take() {
            drop(swap_chain);
            // Swap chain destruction is deferred until the immediate context drops its references.
            unsafe {
                self.context.ClearState();
                self.context.Flush();
            }
        }
    }
}

impl Drop for StartupPresent {
    fn drop(&mut self) {
        self.detach();
    }
}
