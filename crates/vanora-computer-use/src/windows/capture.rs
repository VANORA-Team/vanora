use std::{sync::mpsc::sync_channel, time::Duration};

use anyhow::{Context, Result, ensure};
use image::RgbaImage;
use windows::{
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP},
            Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
                D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
                ID3D11Texture2D,
            },
            Dxgi::{Common::DXGI_FORMAT_B8G8R8A8_UNORM, IDXGIAdapter, IDXGIDevice},
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
            RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize,
        },
    },
    core::{Interface, factory},
};

use super::{Geometry, Source};

const FRAME_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PIXELS: u64 = 32 * 1024 * 1024;

pub(super) fn check_support() -> Result<()> {
    let _apartment = Apartment::enter()?;
    ensure!(
        GraphicsCaptureSession::IsSupported()?,
        "Windows Graphics Capture is unavailable on this desktop"
    );
    Ok(())
}

pub(super) fn read(source: &Source, geometry: Geometry) -> Result<RgbaImage> {
    let _apartment = Apartment::enter()?;
    ensure!(
        u64::from(geometry.width) * u64::from(geometry.height) <= MAX_PIXELS,
        "Windows capture is too large"
    );
    let factory = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .context("get Windows Graphics Capture factory")?;
    let item: GraphicsCaptureItem = unsafe {
        match source {
            Source::Window { handle, .. } => factory.CreateForWindow(*handle),
            Source::Display(handle) => factory.CreateForMonitor(*handle),
        }
    }
    .context("open Windows capture target")?;
    let size = item.Size().context("read Windows capture dimensions")?;
    ensure!(
        size.Width == geometry.width as i32 && size.Height == geometry.height as i32,
        "Windows capture dimensions do not match the target bounds"
    );

    let (device, context) = create_device(D3D_DRIVER_TYPE_HARDWARE)
        .or_else(|_| create_device(D3D_DRIVER_TYPE_WARP))
        .context("create Windows capture device")?;
    let dxgi: IDXGIDevice = device.cast()?;
    let capture_device: IDirect3DDevice =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?.cast()?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &capture_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        1,
        size,
    )
    .context("create Windows frame pool")?;
    let session = pool
        .CreateCaptureSession(&item)
        .context("create Windows capture session")?;
    let capture = ActiveCapture { session, pool };
    // The cursor can obscure a point the model is trying to inspect.
    let _ = capture.session.SetIsCursorCaptureEnabled(false);
    let (ready, frame_event) = sync_channel(1);
    let arrived = TypedEventHandler::new(move |_, _| {
        let _ = ready.try_send(());
        Ok(())
    });
    capture
        .pool
        .FrameArrived(&arrived)
        .context("subscribe to Windows capture frames")?;
    capture
        .session
        .StartCapture()
        .context("start Windows capture")?;
    frame_event
        .recv_timeout(FRAME_TIMEOUT)
        .context("Windows capture did not produce a frame")?;
    let frame = capture
        .pool
        .TryGetNextFrame()
        .context("read Windows capture frame")?;
    ensure!(
        frame.ContentSize()? == size,
        "Windows target resized during capture"
    );
    let surface: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
    let texture: ID3D11Texture2D = unsafe { surface.GetInterface() }?;
    let image = copy_pixels(&device, &context, &texture, geometry)?;
    frame.Close().context("close Windows capture frame")?;
    Ok(image)
}

fn create_device(driver: D3D_DRIVER_TYPE) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }?;
    Ok((
        device.context("D3D11 device unavailable")?,
        context.context("D3D11 context unavailable")?,
    ))
}

fn copy_pixels(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    geometry: Geometry,
) -> Result<RgbaImage> {
    let mut description = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut description) };
    ensure!(
        description.Width == geometry.width
            && description.Height == geometry.height
            && description.Format == DXGI_FORMAT_B8G8R8A8_UNORM,
        "Windows capture texture did not match the approved frame"
    );
    description.Usage = D3D11_USAGE_STAGING;
    description.BindFlags = 0;
    description.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    description.MiscFlags = 0;
    let mut staging = None;
    unsafe { device.CreateTexture2D(&description, None, Some(&mut staging)) }?;
    let staging = staging.context("D3D11 staging texture unavailable")?;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        context.CopyResource(&staging, texture);
        context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
    }
    let _unmap = Mapping {
        context,
        texture: &staging,
    };
    let row_bytes = geometry.width as usize * 4;
    let pitch = mapped.RowPitch as usize;
    ensure!(
        !mapped.pData.is_null() && pitch >= row_bytes,
        "invalid mapped Windows frame"
    );
    let mut rgba = Vec::with_capacity(row_bytes * geometry.height as usize);
    for row in 0..geometry.height as usize {
        // D3D mapped `height` rows at this pitch, each containing `width` BGRA pixels.
        let start = unsafe { mapped.pData.cast::<u8>().add(row * pitch) };
        let pixels = unsafe { std::slice::from_raw_parts(start, row_bytes) };
        for bgra in pixels.as_chunks::<4>().0 {
            rgba.extend_from_slice(&[bgra[2], bgra[1], bgra[0], 255]);
        }
    }
    RgbaImage::from_raw(geometry.width, geometry.height, rgba)
        .context("assemble Windows capture image")
}

struct Mapping<'a> {
    context: &'a ID3D11DeviceContext,
    texture: &'a ID3D11Texture2D,
}

impl Drop for Mapping<'_> {
    fn drop(&mut self) {
        unsafe { self.context.Unmap(self.texture, 0) };
    }
}

struct Apartment;

impl Apartment {
    fn enter() -> Result<Self> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.context("initialize Windows Runtime")?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

struct ActiveCapture {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
}

impl Drop for ActiveCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
