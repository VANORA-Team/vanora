//! Tracks compositor output geometry independently of the portal's capture stream.

use std::{
    collections::BTreeMap,
    env, io,
    os::fd::{AsFd, OwnedFd},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use tokio::{io::unix::AsyncFd, net::UnixStream, runtime::Runtime, time::timeout};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::WaylandError,
    protocol::{wl_callback, wl_output, wl_registry},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

const SYNC_TIMEOUT: Duration = Duration::from_millis(500);

type OutputManager = zxdg_output_manager_v1::ZxdgOutputManagerV1;

pub(super) struct OutputGuard {
    connection: Connection,
    poll: AsyncFd<OwnedFd>,
    queue: EventQueue<OutputState>,
    state: OutputState,
}

impl OutputGuard {
    pub(super) fn connect(runtime: &Runtime) -> Result<Self> {
        let path = compositor_socket()?;
        let (connection, poll) = runtime.block_on(async {
            let socket = timeout(SYNC_TIMEOUT, UnixStream::connect(path))
                .await
                .context("connecting to the Wayland compositor timed out")?
                .context("connect to the Wayland compositor")?;
            let connection = Connection::from_socket(socket.into_std()?)?;
            let fd = connection.as_fd().try_clone_to_owned()?;
            // SAFETY: The registration owns this duplicate until it is dropped.
            let poll = unsafe { AsyncFd::register(fd) }?;
            Ok::<_, anyhow::Error>((connection, poll))
        })?;

        let queue = connection.new_event_queue();
        let handle = queue.handle();
        let registry = connection.display().get_registry(&handle, ());
        let mut guard = Self {
            connection,
            poll,
            queue,
            state: OutputState::default(),
        };
        guard.synchronize(runtime)?;

        let (name, version) = guard
            .state
            .manager
            .context("Wayland compositor does not expose logical output geometry")?;
        let manager: OutputManager = registry.bind(name, version.min(3), &handle, ());
        ensure!(
            !guard.state.outputs.is_empty(),
            "Wayland compositor did not report any outputs"
        );
        guard.state.monitor_topology = true;
        for (&name, output) in &guard.state.outputs {
            ensure!(
                output.version >= 2,
                "Wayland output does not expose scaling"
            );
            let wl_output: wl_output::WlOutput = registry.bind(name, 2, &handle, name);
            manager.get_xdg_output(&wl_output, &handle, name);
        }
        guard.synchronize(runtime)?;
        ensure!(
            guard.state.outputs.values().all(Output::is_complete),
            "Wayland compositor reported incomplete output geometry"
        );
        guard.state.monitor_geometry = true;
        guard.check_changed()?;
        Ok(guard)
    }

    pub(super) fn verify(&mut self, runtime: &Runtime) -> Result<()> {
        self.check_changed()?;
        if let Err(error) = self.synchronize(runtime) {
            self.state.changed = true;
            return Err(error.context("Wayland output tracking became unavailable"));
        }
        self.check_changed()
    }

    pub(super) fn has_single_output(&self) -> bool {
        self.state.outputs.len() == 1
    }

    fn check_changed(&self) -> Result<()> {
        ensure!(
            !self.state.changed,
            "Wayland output configuration changed during the portal grant"
        );
        Ok(())
    }

    fn synchronize(&mut self, runtime: &Runtime) -> Result<()> {
        // A compositor reply makes the check include events still on the socket.
        self.state.synced = false;
        self.connection.display().sync(&self.queue.handle(), ());
        runtime
            .block_on(async { timeout(SYNC_TIMEOUT, self.dispatch_until_synced()).await })
            .context("Wayland compositor did not synchronize output geometry in time")?
    }

    async fn dispatch_until_synced(&mut self) -> Result<()> {
        loop {
            match self.queue.flush() {
                Ok(()) => break,
                Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                    self.poll.writable().await?.clear_ready();
                }
                Err(error) => return Err(error.into()),
            }
        }
        loop {
            self.queue.dispatch_pending(&mut self.state)?;
            if self.state.synced {
                return Ok(());
            }
            if let Some(read) = self.queue.prepare_read() {
                // This private connection has one reader, so the read guard never waits on peers.
                let mut ready = self.poll.readable().await?;
                match read.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                        ready.clear_ready();
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            tokio::task::yield_now().await;
        }
    }
}

fn compositor_socket() -> Result<PathBuf> {
    // A one-shot inherited connection cannot be reused across separate portal grants.
    ensure!(
        env::var_os("WAYLAND_SOCKET").is_none(),
        "Wayland output tracking requires a named compositor socket"
    );
    let display =
        PathBuf::from(env::var_os("WAYLAND_DISPLAY").context("WAYLAND_DISPLAY is unset")?);
    if display.is_absolute() {
        return Ok(display);
    }
    let runtime_dir = PathBuf::from(
        env::var_os("XDG_RUNTIME_DIR")
            .context("XDG_RUNTIME_DIR is unset for the Wayland socket")?,
    );
    ensure!(
        runtime_dir.is_absolute(),
        "XDG_RUNTIME_DIR must be absolute"
    );
    Ok(runtime_dir.join(display))
}

#[derive(Default)]
struct OutputState {
    manager: Option<(u32, u32)>,
    outputs: BTreeMap<u32, Output>,
    monitor_topology: bool,
    monitor_geometry: bool,
    synced: bool,
    changed: bool,
}

struct Output {
    version: u32,
    geometry: Option<(i32, i32, wl_output::Transform)>,
    mode: Option<(i32, i32)>,
    scale: i32,
    logical_position: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
}

impl Output {
    fn new(version: u32) -> Self {
        Self {
            version,
            geometry: None,
            mode: None,
            scale: 1, // wl_output defaults to 1 when a compositor omits the Scale event.
            logical_position: None,
            logical_size: None,
        }
    }

    fn is_complete(&self) -> bool {
        self.geometry.is_some()
            && self
                .mode
                .is_some_and(|(width, height)| width > 0 && height > 0)
            && self.scale > 0
            && self.logical_position.is_some()
            && self
                .logical_size
                .is_some_and(|(width, height)| width > 0 && height > 0)
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for OutputState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let topology_event = match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == wl_output::WlOutput::interface().name => {
                state.outputs.insert(name, Output::new(version));
                true
            }
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == OutputManager::interface().name => {
                state.manager = Some((name, version));
                true
            }
            wl_registry::Event::GlobalRemove { name } => {
                if state.manager.is_some_and(|(manager, _)| manager == name) {
                    state.manager = None;
                    true
                } else {
                    state.outputs.remove(&name).is_some()
                }
            }
            _ => false,
        };
        state.changed |= state.monitor_topology && topology_event;
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for OutputState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.synced = true;
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for OutputState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(name) else {
            return;
        };
        let changed = match event {
            wl_output::Event::Geometry {
                x, y, transform, ..
            } => {
                let geometry = match transform {
                    WEnum::Value(transform) => Some((x, y, transform)),
                    WEnum::Unknown(_) => None,
                };
                std::mem::replace(&mut output.geometry, geometry) != geometry
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } if u32::from(flags) & wl_output::Mode::Current.bits() != 0 => {
                let mode = Some((width, height));
                std::mem::replace(&mut output.mode, mode) != mode
            }
            wl_output::Event::Scale { factor } => {
                std::mem::replace(&mut output.scale, factor) != factor
            }
            _ => false,
        };
        state.changed |= state.monitor_geometry && changed;
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for OutputState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(name) else {
            return;
        };
        let (field, value) = match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                (&mut output.logical_position, (x, y))
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                (&mut output.logical_size, (width, height))
            }
            _ => return,
        };
        // Logical size reflects fractional scale even when wl_output's integer scale is unchanged.
        let changed = field.replace(value) != Some(value);
        state.changed |= state.monitor_geometry && changed;
    }
}

wayland_client::delegate_noop!(OutputState: ignore OutputManager);
