//! Native browser conformance tests run the same workflow against both engines.

use std::path::PathBuf;

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};
use vanora::browser_use::{Browser, NavigationPolicy};
use vanora::protocol::browser_use::{
    Delivery, Engine, ErrorCode, LaunchOptions, Reply, Request, Snapshot, Tab,
};

struct Site {
    url: String,
    task: JoinHandle<()>,
}

impl Drop for Site {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Site {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buffer = [0; 4096];
                    let received = stream.read(&mut buffer).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..received]);
                    let second = request.starts_with("GET /second ");
                    let (title, color) = if second {
                        ("Second fixture", "#9a2020")
                    } else {
                        ("First fixture", "#205040")
                    };
                    let page = format!(
                        r##"<!doctype html>
<meta charset="utf-8"><title>{title}</title>
<style>html {{ background:{color}; }} body {{ min-height:180vh; color:white; }}</style>
<h1>{title}</h1>
<button id="button">Verify action</button>
<label>Input for test <input id="field"></label>
<p id="click">Waiting for click.</p><p id="fill">Waiting for text.</p>
<p id="press">Waiting for key.</p><p id="scroll">Waiting for scroll.</p>
<script>
const button = document.querySelector("#button"), field = document.querySelector("#field");
button.addEventListener("click", event => {{
  document.querySelector("#click").textContent = event.isTrusted ? "Trusted click." : "Synthetic click.";
}});
field.addEventListener("input", () => {{
  document.querySelector("#fill").textContent = "Input received: " + field.value;
}});
field.addEventListener("keydown", event => {{
  if (event.key === "Enter") document.querySelector("#press").textContent =
    event.isTrusted ? "Trusted Enter." : "Synthetic Enter.";
}});
window.addEventListener("scroll", () => {{
  if (window.scrollY > 0) document.querySelector("#scroll").textContent = "Page scrolled.";
}});
</script>"##
                    );
                    let page = if request.starts_with("GET /unicode ") {
                        // Both snapshot text limits and the Firefox title limit split a surrogate pair.
                        format!(
                            "<meta charset=utf-8><title>{}😀</title><body>a{}",
                            "t".repeat(511),
                            "😀".repeat(12_000)
                        )
                    } else {
                        page
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        page.len(),
                        page,
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Self { url, task }
    }
}

async fn open(browser: &mut Browser, url: String) -> Tab {
    match browser.execute(Request::Open { url }).await.unwrap() {
        Reply::Tab {
            tab,
            delivery: Delivery::Delivered,
        } => tab,
        reply => panic!("Expected a newly opened tab, got {reply:?}"),
    }
}

async fn snapshot(browser: &mut Browser, tab: &Tab) -> Snapshot {
    match browser
        .execute(Request::Snapshot {
            tab_id: tab.id.clone(),
        })
        .await
        .unwrap()
    {
        Reply::Snapshot { snapshot } => snapshot,
        reply => panic!("Expected a snapshot, got {reply:?}"),
    }
}

async fn expect_color(browser: &mut Browser, tab: &Tab, rgb: [u8; 3]) {
    let reply = browser
        .execute(Request::Screenshot {
            tab_id: tab.id.clone(),
        })
        .await
        .unwrap();
    let Reply::Screenshot { screenshot } = reply else {
        panic!("Expected a screenshot, got {reply:?}");
    };
    assert_eq!(screenshot.tab.id, tab.id);
    let image = image::load_from_memory(&screenshot.png).unwrap().to_rgb8();
    assert_eq!(
        (image.width(), image.height()),
        (screenshot.width, screenshot.height)
    );
    assert_eq!(image.get_pixel(0, 0).0, rgb);
}

fn binary_from_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

async fn workflow(engine: Engine) {
    let site = Site::start().await;
    let variable = match engine {
        Engine::Chromium => "VANORA_CHROMIUM",
        Engine::Firefox => "VANORA_FIREFOX",
    };
    let options = LaunchOptions {
        engine,
        headless: std::env::var_os("VANORA_BROWSER_TEST_VISIBLE").is_none(),
        browser_path: binary_from_env(variable),
        driver_path: binary_from_env("VANORA_GECKODRIVER"),
    };
    let policy = NavigationPolicy::allow_private_networks();
    let mut browser = Browser::launch_with_policy(options.clone(), policy)
        .await
        .unwrap();
    assert!(browser.is_running());
    assert!(!browser.version().is_empty());

    let first = open(&mut browser, format!("{}/first", site.url)).await;
    let second = open(&mut browser, format!("{}/second", site.url)).await;
    assert_ne!(first.id, second.id);

    let mut isolated = Browser::launch_with_policy(options, policy).await.unwrap();
    let cross_session = isolated
        .execute(Request::Screenshot {
            tab_id: first.id.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(cross_session.code, ErrorCode::TargetChanged);
    assert_eq!(cross_session.delivery, Delivery::NotSent);
    isolated.stop().await.unwrap();

    expect_color(&mut browser, &second, [154, 32, 32]).await;
    expect_color(&mut browser, &first, [32, 80, 64]).await;

    let observed = snapshot(&mut browser, &first).await;
    assert!(observed.text.contains("First fixture"));
    let button = observed
        .elements
        .iter()
        .find(|element| element.role == "button" && element.name.contains("Verify action"))
        .expect("button exposed in the snapshot")
        .reference
        .clone();
    browser
        .execute(Request::Click {
            tab_id: first.id.clone(),
            element_ref: button.clone(),
        })
        .await
        .unwrap();
    assert!(
        snapshot(&mut browser, &first)
            .await
            .text
            .contains("Trusted click.")
    );

    let observed = snapshot(&mut browser, &first).await;
    let field = observed
        .elements
        .iter()
        .find(|element| element.name.contains("Input for test") && element.role == "textbox")
        .expect("input exposed in the snapshot")
        .reference
        .clone();
    browser
        .execute(Request::Fill {
            tab_id: first.id.clone(),
            element_ref: field,
            text: "Vanora 输入".to_owned(),
        })
        .await
        .unwrap();
    assert!(
        snapshot(&mut browser, &first)
            .await
            .text
            .contains("Input received: Vanora 输入")
    );

    browser
        .execute(Request::Press {
            tab_id: first.id.clone(),
            key: "Enter".to_owned(),
        })
        .await
        .unwrap();
    assert!(
        snapshot(&mut browser, &first)
            .await
            .text
            .contains("Trusted Enter.")
    );

    browser
        .execute(Request::Scroll {
            tab_id: first.id.clone(),
            delta_x: 0,
            delta_y: 300,
        })
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if snapshot(&mut browser, &first)
                .await
                .text
                .contains("Page scrolled.")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("scroll updates the rendered page");

    let current = snapshot(&mut browser, &first).await;
    let button = current
        .elements
        .into_iter()
        .find(|element| element.name.contains("Verify action") && element.role == "button")
        .unwrap()
        .reference;
    browser
        .execute(Request::Navigate {
            tab_id: first.id.clone(),
            url: format!("{}/first", site.url),
        })
        .await
        .unwrap();
    let stale = browser
        .execute(Request::Click {
            tab_id: first.id.clone(),
            element_ref: button,
        })
        .await
        .unwrap_err();
    assert_eq!(stale.code, ErrorCode::TargetChanged);
    assert_eq!(stale.delivery, Delivery::NotSent);

    let unicode = open(&mut browser, format!("{}/unicode", site.url)).await;
    assert!(
        snapshot(&mut browser, &unicode)
            .await
            .text
            .starts_with("a😀")
    );

    browser
        .execute(Request::Close {
            tab_id: first.id.clone(),
        })
        .await
        .unwrap();
    let Reply::Tabs { tabs } = browser.execute(Request::Tabs).await.unwrap() else {
        panic!("Expected the remaining tabs");
    };
    assert!(tabs.iter().any(|tab| tab.id == second.id));
    assert!(!tabs.iter().any(|tab| tab.id == first.id));
    browser.stop().await.unwrap();
    assert!(!browser.is_running());
}

#[tokio::test]
#[ignore = "requires an installed native Chromium or Chrome"]
async fn chromium_native() {
    workflow(Engine::Chromium).await;
}

#[tokio::test]
#[ignore = "requires installed native Firefox and geckodriver"]
async fn firefox_native() {
    workflow(Engine::Firefox).await;
}
