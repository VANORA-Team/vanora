use super::*;
use std::{io::Write as _, path::Path};

#[cfg(target_os = "macos")]
#[path = "terminal_smoke/process_image_macos.rs"]
mod process_image_macos;
#[cfg(windows)]
use crate::daemon::process_image_for_smoke as process_image;
#[cfg(target_os = "macos")]
use process_image_macos::process_image;

// Keep typical Retina and mixed-DPI terminal windows below the frame's resize limit.
const WIDTH: u32 = 4096;
const HEIGHT: u32 = 3072;
const OPERATOR_TIMEOUT: Duration = Duration::from_secs(120);
// The native GTK fixture uses these colors in reading order.
const COLORS: [[u8; 3]; 4] = [[224, 48, 84], [52, 215, 89], [50, 113, 226], [239, 188, 45]];

struct Swatches {
    visible: bool,
    span: Option<(f64, f64)>,
}

#[tokio::test]
#[ignore = "requires the installed helper, a native true-color terminal, and an active Vanora preview fixture"]
async fn installed_terminal_renders_computer_use_preview() -> Result<()> {
    let (binary, mut args, title) = installed_fixture()?;
    let tui_pid: u32 = env::var("VANORA_TERMINAL_SMOKE_TUI_PID")
        .context("set VANORA_TERMINAL_SMOKE_TUI_PID to the Vanora process in the named terminal")?
        .parse()
        .context("parse the terminal Vanora PID")?;
    ensure!(tui_pid != 0, "the terminal Vanora PID must be positive");
    let expected_image =
        dunce::canonicalize(&binary).context("resolve the installed Vanora executable")?;
    verify_tui_image(tui_pid, &expected_image)?;
    println!(
        "Verified installed Vanora image for terminal PID {tui_pid} at {}",
        expected_image.display()
    );

    args.push(OsString::from("helper"));
    let token = CancellationToken::new();
    let mut helper = Transport::start(&binary, &args, &token).await?;
    let target = find_target(&mut helper, &title, &token).await?;
    let session_id = "installed-terminal-preview".to_owned();
    let grant = Grant {
        desktop_session_id: session_id.clone(),
        scope: Scope::Target {
            target_id: target.id,
        },
        access: Access::Observe,
        clipboard_write: false,
        max_image_width: WIDTH,
        max_image_height: HEIGHT,
    };
    let opened = result(
        helper
            .request(HelperCommand::Open { grant }, &token)
            .await?,
    )?;
    let Reply::Session {
        frame: Some(baseline),
        ..
    } = opened
    else {
        bail!("the installed helper did not capture the terminal window");
    };
    ensure!(
        !swatches(&decode_pixels(&baseline, WIDTH, HEIGHT)?).visible,
        "close the Computer Use preview before starting the acceptance test"
    );
    verify_tui_image(tui_pid, &expected_image)?;
    save_frame("terminal-before.png", &baseline)?;

    println!("Open /computer preview in the named terminal.");
    let observe = Request::Observe {
        desktop_session_id: session_id.clone(),
        crop: None,
    };
    let (preview, span) = wait_for_terminal(
        &mut helper,
        &observe,
        &token,
        "show the four preview colors with room to the right and below",
        |_, _, swatches| swatches.span,
    )
    .await?;
    verify_tui_image(tui_pid, &expected_image)?;
    save_frame("terminal-preview.png", &preview)?;

    println!(
        "Shrink the terminal window by at least 15% in both directions, leaving the preview open."
    );
    let (resized, resized_span) = wait_for_terminal(
        &mut helper,
        &observe,
        &token,
        "resize and redraw the full preview",
        |frame, _, swatches| {
            swatches.span.filter(|new_span| {
                frame.width * 100 <= preview.width * 85
                    && frame.height * 100 <= preview.height * 85
                    && (new_span.0 < span.0 * 0.9 || new_span.1 < span.1 * 0.9)
            })
        },
    )
    .await?;
    verify_tui_image(tui_pid, &expected_image)?;
    save_frame("terminal-preview-resized.png", &resized)?;
    println!(
        "Preview resized from {}×{} to {}×{}. Press Escape in the named terminal.",
        preview.width, preview.height, resized.width, resized.height
    );

    let (dismissed, ()) = wait_for_terminal(
        &mut helper,
        &observe,
        &token,
        "dismiss the preview with Escape",
        |frame, _, swatches| {
            (!swatches.visible
                && (frame.width, frame.height) == (resized.width, resized.height)
                && frame.data != resized.data)
                .then_some(())
        },
    )
    .await?;
    verify_tui_image(tui_pid, &expected_image)?;
    save_frame("terminal-dismissed.png", &dismissed)?;
    println!(
        "Captured the terminal before, during, after resizing, and after dismissing its preview. Swatch span changed from {span:?} to {resized_span:?}."
    );

    println!("Reopen /computer preview in the named terminal.");
    let (reopened, ()) = wait_for_terminal(
        &mut helper,
        &observe,
        &token,
        "reopen the preview on the still-active grant",
        |frame, _, swatches| {
            (swatches.span.is_some()
                && (frame.width, frame.height) == (resized.width, resized.height))
                .then_some(())
        },
    )
    .await?;
    verify_tui_image(tui_pid, &expected_image)?;
    save_frame("terminal-preview-reopened.png", &reopened)?;

    let opened_pixels = decode_pixels(&reopened, WIDTH, HEIGHT)?;
    let dismissed_pixels = decode_pixels(&dismissed, WIDTH, HEIGHT)?;
    let heading = preview_heading(&opened_pixels, &dismissed_pixels)
        .context("the reopened preview did not render a distinct heading")?;
    println!("Press S to stop Computer Use, leaving the preview open.");
    let (stopped, ()) = wait_for_terminal(
        &mut helper,
        &observe,
        &token,
        "clear the stopped desktop frame while retaining the preview heading",
        |_, image, swatches| {
            (!swatches.visible && heading_is_visible(&opened_pixels, image, &heading)).then_some(())
        },
    )
    .await?;
    verify_tui_image(tui_pid, &expected_image)?;
    save_frame("terminal-preview-stopped.png", &stopped)?;

    let closed = result(
        helper
            .execute(
                Request::Close {
                    desktop_session_id: session_id,
                },
                &token,
            )
            .await?,
    )?;
    ensure!(
        matches!(closed, Reply::Session { session, .. } if session.state == SessionState::Closed)
    );
    stop(helper).await
}

fn verify_tui_image(pid: u32, expected: &Path) -> Result<()> {
    let image =
        process_image(pid).with_context(|| format!("read the executable of terminal PID {pid}"))?;
    let image = dunce::canonicalize(&image)
        .with_context(|| format!("resolve the executable of terminal PID {pid}"))?;
    ensure!(
        image == expected,
        "terminal PID {pid} runs {}, expected the installed executable {}",
        image.display(),
        expected.display()
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn process_image(pid: u32) -> Result<PathBuf> {
    Ok(std::fs::read_link(format!("/proc/{pid}/exe"))?)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn process_image(_pid: u32) -> Result<PathBuf> {
    bail!("terminal process identity is unavailable on this platform")
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn terminal_smoke_checks_the_running_executable_path() -> Result<()> {
    let pid = std::process::id();
    let image = dunce::canonicalize(env::current_exe()?)?;
    verify_tui_image(pid, &image)?;
    let wrong = image.with_extension("different-image");
    let error = verify_tui_image(pid, &wrong).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("expected the installed executable")
    );
    Ok(())
}

async fn wait_for_terminal<T>(
    helper: &mut Transport,
    request: &Request,
    token: &CancellationToken,
    stage: &str,
    matches: impl Fn(&Frame, &RgbaImage, Swatches) -> Option<T>,
) -> Result<(Frame, T)> {
    timeout(OPERATOR_TIMEOUT, async {
        loop {
            let reply = helper.execute(request.clone(), token).await?;
            match result(reply) {
                Ok(Reply::Observation { frame }) => {
                    let image = decode_pixels(&frame, WIDTH, HEIGHT)?;
                    if let Some(value) = matches(&frame, &image, swatches(&image)) {
                        return Ok((frame, value));
                    }
                }
                // A native compositor may drop a frame while the window is being resized.
                Err(error)
                    if error
                        .downcast_ref::<Failure>()
                        .is_some_and(|error| error.code == ErrorCode::CaptureUnavailable) => {}
                Err(error) => return Err(error),
                _ => bail!("expected a fresh observation of the terminal window"),
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .with_context(|| format!("the terminal did not {stage}"))?
}

fn preview_heading(opened: &RgbaImage, dismissed: &RgbaImage) -> Option<(u32, Vec<u32>)> {
    if opened.dimensions() != dismissed.dimensions() {
        return None;
    }
    // The first text line is above the image. Sample pixels that distinguish it from the
    // same terminal at the same size with the preview dismissed.
    let width = opened.width() / 2;
    let minimum = (width / 20).max(16) as usize;
    (0..opened.height() / 10).find_map(|y| {
        let columns = (0..width)
            .filter(|x| opened[(*x, y)] != dismissed[(*x, y)])
            .collect::<Vec<_>>();
        (columns.len() >= minimum).then_some((y, columns))
    })
}

fn heading_is_visible(opened: &RgbaImage, image: &RgbaImage, heading: &(u32, Vec<u32>)) -> bool {
    let (y, columns) = heading;
    image.dimensions() == opened.dimensions()
        && columns
            .iter()
            .filter(|x| opened[(**x, *y)] == image[(**x, *y)])
            .count()
            * 10
            >= columns.len() * 9
}

fn swatches(image: &RgbaImage) -> Swatches {
    let mut totals = [[0_u64; 4]; 4];
    let right_edge = image.width() - image.width().div_ceil(100);
    let bottom_edge = image.height() - image.height().div_ceil(100);
    for (x, y, pixel) in image.enumerate_pixels() {
        if pixel[3] >= 192
            && let Some(index) = COLORS.iter().position(|color| {
                color
                    .iter()
                    .zip(pixel.0)
                    .all(|(expected, actual)| expected.abs_diff(actual) <= 24)
            })
        {
            let [count, sum_x, sum_y, edge_count] = &mut totals[index];
            *count += 1;
            *sum_x += u64::from(x);
            *sum_y += u64::from(y);
            *edge_count += u64::from(x >= right_edge || y >= bottom_edge);
        }
    }
    let minimum = (u64::from(image.width()) * u64::from(image.height()) / 500).max(64);
    if totals.iter().any(|totals| totals[0] < minimum) {
        return Swatches {
            visible: totals.iter().any(|totals| totals[0] >= minimum),
            span: None,
        };
    }
    let [top_left, top_right, bottom_left, bottom_right] =
        totals.map(|[count, x, y, _]| (x as f64 / count as f64, y as f64 / count as f64));
    let span_x = (top_right.0 - top_left.0).min(bottom_right.0 - bottom_left.0);
    let span_y = (bottom_left.1 - top_left.1).min(bottom_right.1 - top_right.1);
    // A resize can expose the previous raster clipped to the new window. The source has
    // equally sized swatches and a margin, so wait for both the areas and the edges to fit.
    let largest = totals
        .into_iter()
        .map(|[count, _, _, _]| count)
        .max()
        .unwrap_or(0);
    let complete = totals
        .into_iter()
        .all(|[count, _, _, edge_count]| count * 100 >= largest * 85 && edge_count * 1000 <= count);
    Swatches {
        visible: true,
        span: (complete
            && span_x >= f64::from(image.width()) * 0.04
            && span_y >= f64::from(image.height()) * 0.04)
            .then_some((span_x, span_y)),
    }
}

#[test]
fn terminal_swatches_reject_a_clipped_raster() {
    let full = RgbaImage::from_fn(160, 120, |x, y| {
        let [r, g, b] = match (x, y) {
            (20..=69, 15..=54) => COLORS[0],
            (80..=129, 15..=54) => COLORS[1],
            (20..=69, 65..=104) => COLORS[2],
            (80..=129, 65..=104) => COLORS[3],
            _ => [16, 24, 32],
        };
        image::Rgba([r, g, b, 255])
    });
    assert!(swatches(&full).span.is_some());
    for (width, height) in [(129, 120), (160, 104), (129, 104)] {
        let clipped = image::imageops::crop_imm(&full, 0, 0, width, height).to_image();
        let swatches = swatches(&clipped);
        assert!(swatches.visible && swatches.span.is_none());
    }
}

fn save_frame(name: &str, frame: &Frame) -> Result<()> {
    if let Some(directory) = env::var_os("VANORA_TERMINAL_SMOKE_ARTIFACTS") {
        let path = PathBuf::from(directory).join(name);
        let bytes = STANDARD
            .decode(&frame.data)
            .context("decode terminal image")?;
        std::fs::File::create_new(&path)
            .and_then(|mut file| file.write_all(&bytes))
            .with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}
