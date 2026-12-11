//! Navigation and rows for the shared device circles panel.

use super::*;

impl Menu {
    pub(super) fn new(screen: Screen, title: impl Into<String>) -> Self {
        Self {
            screen,
            title: title.into(),
            details: Vec::new(),
            rows: Vec::new(),
            selected: 0,
            scroll: 0,
        }
    }

    pub(super) fn row(&mut self, text: impl Into<String>, choice: Choice) {
        self.rows.push(Row {
            text: text.into(),
            choice,
        });
    }
}

impl Device {
    pub(super) fn title(&self) -> String {
        format!("[Circle] {} / {}", self.circle.name, self.info.name)
    }
}

pub(super) async fn load(screen: Screen, client: &CircleClient, workspace: &Path) -> Result<Menu> {
    Ok(match screen.clone() {
        Screen::Circles => {
            let CircleList {
                account_id,
                username,
                circles,
                invitations_enabled,
            } = client.list().await?;
            let mut menu = Menu::new(screen, "Device circles");
            if let Some(username) = username {
                menu.details.push(format!("Your username  {username}"));
            }
            if circles.is_empty() {
                menu.details.push("You have no device circles yet.".into());
            }
            for circle in circles {
                menu.row(
                    circle.name.clone(),
                    Choice::Open(Screen::Circle {
                        circle,
                        account: account_id,
                    }),
                );
            }
            menu.row("Create circle…", Choice::Edit(Edit::Create));
            if invitations_enabled {
                menu.row("Join with invitation code…", Choice::Edit(Edit::Join));
            }
            menu.row(
                "Device default folders…",
                Choice::Open(Screen::RelayWorkspaces),
            );
            menu.row("Refresh circles", Choice::Refresh);
            menu
        }
        Screen::RelayWorkspaces => {
            let core = crate::cli::start_circle_core(workspace).await?;
            let settings = relay_workspace_settings(&core, None).await?;
            let workspaces: Option<
                Vec<crate::protocol::shared_circle::SharedWorkspacePublication>,
            > = serde_json::from_value(settings)?;
            let mut menu = Menu::new(screen.clone(), "Device default folders");
            if let Some(workspaces) = workspaces.as_ref() {
                menu.details.push(format!(
                    "{} allowed on this device.",
                    folder_count(workspaces.len())
                ));
            } else {
                menu.details
                    .push("Set the default folders this device can share across circles.".into());
            }
            let paths = workspace_paths(workspaces, workspace);
            menu.row(
                "Edit default folders…",
                Choice::Edit(Edit::RelayWorkspaces {
                    paths,
                    return_to: Box::new(screen),
                }),
            );
            menu
        }
        Screen::AddDevice {
            circle,
            account,
            member_count,
        } => {
            let core = crate::cli::start_circle_core(workspace).await?;
            let settings = relay_workspace_settings(&core, None).await?;
            let workspaces: Option<
                Vec<crate::protocol::shared_circle::SharedWorkspacePublication>,
            > = serde_json::from_value(settings)?;
            build_add_device_menu(circle, account, member_count, workspaces, workspace)
        }
        Screen::Circle { circle, account } => {
            let (devices, members, access) = tokio::try_join!(
                client.devices(circle.id),
                client.members(circle.id),
                client.list()
            )?;
            let devices: Vec<CircleDevice> = serde_json::from_value(devices)?;
            let online = devices.iter().filter(|device| device.online).count();
            let mut menu = Menu::new(screen, &circle.name);
            menu.details.push(format!(
                "{} members · {online}/{} devices online",
                members.len(),
                devices.len()
            ));
            let inherited = devices.iter().any(|device| device.workspace_ids.is_none());
            for info in devices {
                let status = if info.online { "Online" } else { "Offline" };
                menu.row(
                    format!("{status}  {}", info.name),
                    Choice::Open(Screen::Device(Device::new(circle.clone(), info, account))),
                );
            }
            let member_count = members.len();
            menu.row(
                "Add this device…",
                Choice::Open(Screen::AddDevice {
                    circle: circle.clone(),
                    account,
                    member_count,
                }),
            );
            if access.invitations_enabled {
                let message = if inherited {
                    "Anyone who joins will be able to access all default folders on devices using device defaults. Create invitation?"
                } else {
                    "Create a one-use invitation to this circle?"
                };
                menu.row(
                    "Generate invitation code…",
                    Choice::Confirm(message, Change::Invite(circle.id)),
                );
            }
            for mut member in members {
                let label = if member.account_id == account {
                    if member.username.is_none() {
                        member.username = client.oauth_username();
                    }
                    match &member.username {
                        Some(username) => format!("{username} · You"),
                        None => "You".to_owned(),
                    }
                } else {
                    member
                        .username
                        .clone()
                        .unwrap_or_else(|| "Member".to_owned())
                };
                menu.row(
                    label,
                    Choice::Open(Screen::Member {
                        circle: circle.clone(),
                        account,
                        member,
                    }),
                );
            }
            menu.row("Refresh members and devices", Choice::Refresh);
            let message = if member_count == 1 {
                "Leave this circle and withdraw your devices? The circle closes when the last member leaves."
            } else {
                "Leave this circle and withdraw your devices from it?"
            };
            menu.row(
                "Leave circle…",
                Choice::Confirm(
                    message,
                    Change::Remove {
                        circle,
                        account,
                        member: account,
                    },
                ),
            );
            menu
        }
        Screen::Member {
            circle,
            account,
            member,
        } => {
            let mut menu = Menu::new(screen, "Circle member");
            let username = member.username.as_deref().unwrap_or("Unavailable");
            menu.details.push(format!("Username  {username}"));
            if member.account_id == account {
                menu.details.push("You".into());
            } else {
                menu.row(
                    "Remove member…",
                    Choice::Confirm(
                        "Remove this member and withdraw their devices from this circle?",
                        Change::Remove {
                            circle,
                            account,
                            member: member.account_id,
                        },
                    ),
                );
            }
            menu
        }
        Screen::Device(mut device) => {
            let devices: Vec<CircleDevice> =
                serde_json::from_value(client.devices(device.circle.id).await?)?;
            let Some(info) = devices
                .into_iter()
                .find(|info| info.host_id == device.info.host_id)
            else {
                let mut menu = Menu::new(screen, device.title());
                menu.details
                    .push("This device is no longer published.".into());
                menu.row("Refresh device", Choice::Refresh);
                return Ok(menu);
            };
            device.info = info;
            let mut menu = Menu::new(Screen::Device(device.clone()), device.title());
            menu.details.push(format!(
                "{} · {}",
                device.circle.name,
                if device.info.online {
                    "Online"
                } else {
                    "Offline"
                }
            ));
            if device.info.online {
                let details = async {
                    let core = crate::cli::start_circle_core(workspace).await?;
                    client
                        .device_details(&core, device.circle.id, &device.info.host_id)
                        .await
                }
                .await;
                match details {
                    Ok((workspaces, tasks)) => {
                        for workspace in workspaces {
                            menu.row(
                                format!("Run task in {}…", workspace.name),
                                Choice::Edit(Edit::Run {
                                    device: device.clone(),
                                    workspace: workspace.id,
                                }),
                            );
                        }
                        for task in tasks {
                            menu.row(
                                format!("{} · Task {}", task.status.as_str(), task.id),
                                Choice::Open(Screen::Task {
                                    device: device.clone(),
                                    id: task.id,
                                }),
                            );
                        }
                    }
                    Err(error) => menu
                        .details
                        .push(format!("Could not load workspaces and tasks: {error:#}")),
                }
            }
            menu.row("Refresh workspaces and tasks", Choice::Refresh);
            if device.account == device.info.owner_account_id {
                menu.row(
                    "Withdraw device…",
                    Choice::Confirm(
                        "Withdraw this device and stop sharing all its workspaces in this circle?",
                        Change::Withdraw(device),
                    ),
                );
            }
            menu
        }
        Screen::Task { device, id } => {
            let core = crate::cli::start_circle_core(workspace).await?;
            let task = client
                .device_request(
                    &core,
                    device.circle.id,
                    &device.info.host_id,
                    &CircleTaskRequest::Status { task_id: id },
                )
                .await?;
            task_menu(device, serde_json::from_value(task)?)
        }
        Screen::Invitation(code) => {
            let mut menu = Menu::new(screen, "Circle invitation");
            menu.details.push(code.clone());
            menu.details.push("This code can be used once.".into());
            menu.row(
                "Copy invitation code",
                Choice::Copy("circle invitation code", code),
            );
            menu
        }
    })
}

pub(super) fn task_menu(device: Device, task: SharedCircleTask) -> Menu {
    let mut menu = Menu::new(
        Screen::Task {
            device: device.clone(),
            id: task.id,
        },
        "Shared-circle task",
    );
    menu.details
        .push(format!("{} · {}", device.info.name, task.status.as_str()));
    menu.details.push(format!("Task ID  {}", task.id));
    menu.row("Refresh task status", Choice::Refresh);
    if !task.status.is_terminal() {
        menu.row(
            "Cancel task…",
            Choice::Confirm(
                "Cancel this remote task?",
                Change::Task {
                    device,
                    operation: CircleTaskRequest::Cancel { task_id: task.id },
                },
            ),
        );
    }
    if let Some(result) = task.result {
        menu.details.push(result.clone());
        menu.row("Copy task result", Choice::Copy("task result", result));
    }
    menu
}

pub(super) fn build_add_device_menu(
    circle: CircleSummary,
    account: Uuid,
    member_count: usize,
    workspaces: Option<Vec<crate::protocol::shared_circle::SharedWorkspacePublication>>,
    fallback_workspace: &Path,
) -> Menu {
    let screen = Screen::AddDevice {
        circle: circle.clone(),
        account,
        member_count,
    };
    let mut menu = Menu::new(screen.clone(), "Add this device");
    menu.details.push(format!(
        "Choose what \"{}\" can access on this device.",
        circle.name
    ));
    let edit_defaults = Edit::RelayWorkspaces {
        paths: workspace_paths(workspaces.clone(), fallback_workspace),
        return_to: Box::new(screen),
    };
    match workspaces {
        Some(workspaces) if !workspaces.is_empty() => {
            let count = folder_count(workspaces.len());
            menu.details.push(format!("Device default: {count}."));
            menu.row(
                format!("Use device default ({count})…"),
                Choice::Edit(Edit::Publish {
                    circle: circle.clone(),
                    account,
                    member_count,
                    follow_relay_workspaces: true,
                }),
            );
            menu.row(
                "Choose specific folders for this circle…",
                Choice::Edit(Edit::Publish {
                    circle,
                    account,
                    member_count,
                    follow_relay_workspaces: false,
                }),
            );
            menu.row("Edit device default folders…", Choice::Edit(edit_defaults));
        }
        Some(_) => {
            menu.details
                .push("Device default: 0 folders allowed (access paused).".into());
            menu.row("Edit device default folders…", Choice::Edit(edit_defaults));
            menu.row(
                "Use device default (0 folders)…",
                Choice::Edit(Edit::Publish {
                    circle: circle.clone(),
                    account,
                    member_count,
                    follow_relay_workspaces: true,
                }),
            );
            menu.row(
                "Choose specific folders for this circle…",
                Choice::Edit(Edit::Publish {
                    circle,
                    account,
                    member_count,
                    follow_relay_workspaces: false,
                }),
            );
        }
        None => {
            menu.details.push(
                "Tip: Set default folders once to reuse them across personal circles.".into(),
            );
            menu.row(
                "Choose folders for this circle…",
                Choice::Edit(Edit::Publish {
                    circle,
                    account,
                    member_count,
                    follow_relay_workspaces: false,
                }),
            );
            menu.row(
                "Set device default folders first…",
                Choice::Edit(edit_defaults),
            );
        }
    }
    menu
}

fn folder_count(count: usize) -> String {
    if count == 1 {
        "1 folder".into()
    } else {
        format!("{count} folders")
    }
}

fn workspace_paths(
    workspaces: Option<Vec<crate::protocol::shared_circle::SharedWorkspacePublication>>,
    fallback: &Path,
) -> String {
    workspaces
        .map(|workspaces| {
            workspaces
                .into_iter()
                .map(|workspace| workspace.path)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_else(|| fallback.display().to_string())
}
