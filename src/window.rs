use crate::{
    config::{APP_ID, AppPreferences, CONFIG_VERS, load_preferences, update_config},
    fl,
    logic::{
        DeviceInfo, PingResult, TailscaleState, clear_status, copy_to_clipboard,
        default_download_dir, fetch_state, format_bytes, login_new_account, ping_device,
        receive_files, send_files,
        set_advertise_exit_node, set_advertised_routes, set_connected, set_exit_node,
        set_exit_node_allow_lan, set_magic_dns, set_routes, set_ssh, switch_account,
    },
    notifications::*,
    tailscale_api::TailscaleClient,
};
use cosmic::{
    Action, Element, Task,
    app::Core,
    applet::{menu_button, padded_control},
    cosmic_config::Config,
    dialog::file_chooser::{self, FileFilter},
    iced::{
        self, Alignment, Length, Limits, Padding, Subscription,
        core::{text::Wrapping, window},
        platform_specific::shell::commands::popup::{destroy_popup, get_popup},
        widget::{column, row},
        window::Id,
    },
    task,
    widget::{button, container, dropdown, icon, scrollable, settings, text, text_input, toggler},
};
use std::{fmt::Debug, time::Duration};
use url::Url;

/// Popup width. `applet::popup_container` autosizes its content to the standard
/// applet width, so the positioner is capped to the same value rather than
/// fighting it — previously the positioner asked for 480–1440 while the
/// container clamped content to 360, and individual tabs set their own widths
/// on top of that, so every tab rendered at a different size.
const POPUP_WIDTH: f32 = 360.0;
const POPUP_MAX_HEIGHT: f32 = 720.0;
const STATUS_CLEAR_TIME: u64 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Status,
    TailDrop,
    Devices,
    Settings,
}

/// Holds the applet's state
pub struct Window {
    core: Core,
    config: Config,
    client: TailscaleClient,
    popup: Option<Id>,
    state: TailscaleState,
    active_tab: Tab,
    selected_device_idx: Option<usize>,
    selected_device_name: String,
    send_files: Vec<String>,
    send_file_status: String,
    files_sent: bool,
    receive_file_status: String,
    exit_node_names: Vec<String>,
    sel_exit_node_idx: Option<usize>,
    acct_names: Vec<String>,
    selected_device_detail_idx: Option<usize>,
    ping_result: Option<PingResult>,
    ping_in_progress: bool,
    subnet_input: String,
    preferences: AppPreferences,
    previous_connected_state: bool,
    previous_device_count: usize,
    notifications_initialized: bool,
    initial_load_done: bool,
}

/// Messages to be sent to the Libcosmic Update function
#[derive(Clone, Debug)]
pub enum Message {
    // Popup
    TogglePopup,
    PopupClosed(Id),
    TabSelected(Tab),

    // Polling
    IpnEvent,
    StateLoaded(Result<TailscaleState, String>),

    // Connection
    EnableSSH(bool),
    AcceptRoutes(bool),
    ConnectDisconnect(bool),
    ToggleMagicDns(bool),

    // Accounts
    SwitchAccount(usize),
    LoginNewAccount,

    // Tails Drop
    DeviceSelected(usize),
    ChooseFiles,
    FilesSelected(Vec<Url>),
    SendFiles,
    FilesSent(Option<String>),
    FileChoosingCancelled,
    RecieveFiles,
    FilesRecieved(String),
    ClearTailDropStatus,

    // Exit Node
    ExitNodeSelected(usize),
    AllowExitNodeLanAccess(bool),
    UpdateIsExitNode(bool),

    // Device details
    SelectDeviceDetail(usize),
    PingDevice(String),
    PingCompleted(Result<PingResult, String>),
    CopyToClipboard(String),

    // Subnets
    SubnetInput(String),
    AddSubnet,
    RemoveSubnet(usize),

    // Settings
    SetAutoConnect(bool),
    SetNotificationsEnabled(bool),
    SetNotifyConnection(bool),
    SetNotifyFiles(bool),
    SetNotifyDevice(bool),
    SetIconStyle(bool),
    ChooseDownloadDir,
    DownloadDirSelected(Vec<Url>),
    DownloadDirCancelled,

    ActionCompleted(Result<(), String>),
}

impl cosmic::Application for Window {
    type Executor = cosmic::executor::multi::Executor;
    type Flags = ();
    type Message = Message;
    const APP_ID: &'static str = APP_ID;

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, _flags: Self::Flags) -> (Window, Task<Action<Self::Message>>) {
        let client = TailscaleClient::new();
        let preferences = load_preferences();

        // Set the start up state of the application using the above variables
        let window = Window {
            core,
            config: Config::new(APP_ID, CONFIG_VERS).unwrap(),
            client: client.clone(),
            popup: None,
            state: TailscaleState::default(),
            active_tab: Tab::Status,
            selected_device_idx: Some(0),
            selected_device_name: fl!("select-default"),
            send_files: Vec::new(),
            send_file_status: String::new(),
            files_sent: false,
            receive_file_status: String::new(),
            exit_node_names: vec![fl!("none-default")],
            sel_exit_node_idx: preferences.exit_node_idx,
            acct_names: Vec::new(),
            selected_device_detail_idx: None,
            ping_result: None,
            ping_in_progress: false,
            subnet_input: String::new(),
            preferences,
            previous_connected_state: false,
            previous_device_count: 0,
            notifications_initialized: false,
            initial_load_done: false,
        };

        // Kick off the initial async state load
        let init_client = client;
        let task = cosmic::task::future(async move {
            match fetch_state(&init_client).await {
                Ok(state) => Message::StateLoaded(Ok(state)),
                Err(e) => Message::StateLoaded(Err(e.to_string())),
            }
        });

        (window, task)
    }

    // The function that is called when the applet is closed
    fn on_close_requested(&self, id: window::Id) -> Option<Message> {
        Some(Message::PopupClosed(id))
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        Subscription::run_with("ipn-bus", |_| {
            let client = TailscaleClient::new();
            iced::stream::channel(
                64,
                move |output: iced::futures::channel::mpsc::Sender<Message>| async move {
                    loop {
                        let mut sender = output.clone();
                        let result = client
                            .run_ipn_bus_listener(move || {
                                let _ = sender.try_send(Message::IpnEvent);
                            })
                            .await;
                        if let Err(e) = result {
                            eprintln!("IPN bus listener disconnected: {e}");
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                },
            )
        })
    }

    // Libcosmic's update function
    fn update(&mut self, message: Self::Message) -> Task<Action<Self::Message>> {
        let mut tasks: Vec<Task<Action<Message>>> = Vec::new();
        match message {
            Message::TogglePopup => {
                return if let Some(p) = self.popup.take() {
                    self.receive_file_status = String::new();
                    destroy_popup(p)
                } else {
                    let new_id = Id::unique();
                    self.popup.replace(new_id);

                    let mut popup_settings = self.core.applet.get_popup_settings(
                        self.core.main_window_id().unwrap(),
                        new_id,
                        None,
                        None,
                        None,
                    );

                    popup_settings.positioner.size_limits = popup_size_limits();

                    get_popup(popup_settings)
                };
            }
            Message::TabSelected(tab) => {
                self.active_tab = tab;
            }
            Message::PopupClosed(id) => {
                if self.popup.as_ref() == Some(&id) {
                    self.popup = None;
                }
            }
            Message::IpnEvent => {
                let client = self.client.clone();
                tasks.push(task::future(async move {
                    match fetch_state(&client).await {
                        Ok(state) => Message::StateLoaded(Ok(state)),
                        Err(e) => Message::StateLoaded(Err(e.to_string())),
                    }
                }));
            }
            Message::StateLoaded(result) => {
                match result {
                    Ok(new_state) => {
                        // Notifications for state changes
                        if self.notifications_initialized && self.preferences.notifications_enabled
                        {
                            if self.preferences.notify_on_connection_change
                                && new_state.connected != self.previous_connected_state
                            {
                                notify_connection_change(new_state.connected);
                            }

                            if self.preferences.notify_on_new_device
                                && new_state.devices.len() > self.previous_device_count
                            {
                                for dev in &new_state.devices {
                                    if !self.state.devices.iter().any(|device| device.id == dev.id)
                                    {
                                        notify_new_device(&dev.name);
                                    }
                                }
                            }

                            if self.preferences.notify_on_incoming_files
                                && !new_state.waiting_files.is_empty()
                            {
                                notify_incoming_files();
                            }
                        }

                        self.previous_connected_state = new_state.connected;
                        self.previous_device_count = new_state.devices.len();
                        self.notifications_initialized = true;

                        // Update derived UI state. Format account labels as
                        // "name (tailnet)" so users can disambiguate when the
                        // same name spans multiple tailnets.
                        self.acct_names = new_state
                            .accounts
                            .iter()
                            .map(|acct| {
                                // Only qualify with the tailnet when it adds
                                // something: for a personal tailnet it equals
                                // the account name, which rendered as
                                // "someone@example.com (someone@example.com)".
                                if acct.tailnet.is_empty() || acct.tailnet == acct.name {
                                    acct.name.clone()
                                } else {
                                    format!("{} ({})", acct.name, acct.tailnet)
                                }
                            })
                            .collect();

                        // Exit node dropdown names
                        let mut en_names = vec![fl!("none-default")];
                        for dev in &new_state.exit_node_options {
                            en_names.push(dev.name.clone());
                        }
                        self.exit_node_names = en_names;

                        // Auto-connect on first load if configured
                        if !self.initial_load_done
                            && self.preferences.auto_connect
                            && !new_state.connected
                        {
                            let client = self.client.clone();
                            tasks.push(task::future(async move {
                                let _ = set_connected(&client, true).await;
                                Message::ActionCompleted(Ok(()))
                            }));
                        }

                        self.initial_load_done = true;
                        self.state = new_state;
                    }
                    Err(e) => {
                        if e.contains("not found") || e.contains("Socket") {
                            eprintln!("tailscaled socket not found");
                        } else if e.contains("operator") || e.contains("403") {
                            eprintln!("tailscale operator not set");
                        } else {
                            eprintln!("Error: {e}");
                        }
                    }
                }
            }
            Message::EnableSSH(enabled) => {
                let client = self.client.clone();
                tasks.push(task::future(async move {
                    match set_ssh(&client, enabled).await {
                        Ok(()) => Message::ActionCompleted(Ok(())),
                        Err(e) => Message::ActionCompleted(Err(format!("set_ssh: {e}"))),
                    }
                }));
            }
            Message::AcceptRoutes(accepted) => {
                let client = self.client.clone();
                tasks.push(task::future(async move {
                    match set_routes(&client, accepted).await {
                        Ok(()) => Message::ActionCompleted(Ok(())),
                        Err(e) => Message::ActionCompleted(Err(format!("set_routes: {e}"))),
                    }
                }));
            }
            Message::ConnectDisconnect(connection) => {
                let client = self.client.clone();
                let notify = self.preferences.notifications_enabled
                    && self.preferences.notify_on_connection_change;
                tasks.push(task::future(async move {
                    let result = set_connected(&client, connection).await;
                    if notify && result.is_ok() {
                        notify_connection_change(connection);
                    }
                    match result {
                        Ok(()) => Message::ActionCompleted(Ok(())),
                        Err(e) => Message::ActionCompleted(Err(format!("set_connected: {e}"))),
                    }
                }));
            }
            Message::ToggleMagicDns(enabled) => {
                let client = self.client.clone();
                tasks.push(task::future(async move {
                    match set_magic_dns(&client, enabled).await {
                        Ok(()) => Message::ActionCompleted(Ok(())),
                        Err(e) => Message::ActionCompleted(Err(format!("set_magic_dns: {e}"))),
                    }
                }));
            }
            Message::SwitchAccount(new_acct) => {
                if let Some(acct) = self.state.accounts.get(new_acct) {
                    let client = self.client.clone();
                    let profile_id = acct.id.clone();
                    let acct_name = acct.name.clone();
                    let notify = self.preferences.notifications_enabled;
                    tasks.push(task::future(async move {
                        let _ = switch_account(&client, &profile_id).await;
                        if notify {
                            notify_account_switched(&acct_name);
                        }
                        Message::ActionCompleted(Ok(()))
                    }));
                }
            }
            Message::LoginNewAccount => {
                let client = self.client.clone();
                tasks.push(task::future(async move {
                    match login_new_account(&client).await {
                        Ok(()) => Message::ActionCompleted(Ok(())),
                        Err(e) => Message::ActionCompleted(Err(e.to_string())),
                    }
                }));
            }
            Message::DeviceSelected(device) => {
                self.selected_device_idx = Some(device);
                self.selected_device_name = self
                    .state
                    .device_names
                    .get(device)
                    .cloned()
                    .unwrap_or_else(|| fl!("select-default"));

                if self.files_sent {
                    self.files_sent = false;
                }
            }
            Message::ChooseFiles => {
                tasks.push(task::future(async move {
                    let file_filter = FileFilter::new("Any").glob("*.*");
                    let dialog = file_chooser::open::Dialog::new()
                        .title("Choose a file or files...")
                        .filter(file_filter);

                    let msg = match dialog.open_files().await {
                        Ok(file_responses) => {
                            Message::FilesSelected(file_responses.urls().to_vec())
                        }
                        Err(file_chooser::Error::Cancelled) => Message::FileChoosingCancelled,
                        Err(e) => {
                            eprintln!("Choosing a file or files went wrong: {e}");
                            Message::FileChoosingCancelled
                        }
                    };

                    msg
                }));
            }
            Message::FilesSelected(urls) => {
                for url in urls.iter() {
                    if let Ok(path) = url.to_file_path() {
                        if path.exists() {
                            if let Some(path) = path.to_str() {
                                self.send_files.push(path.to_string());
                            }
                        }
                    }
                    self.files_sent = false;
                    return self.reopen_popup();
                }
            }
            Message::SendFiles => {
                if self.selected_device_name != fl!("select-default") && !self.send_files.is_empty()
                {
                    self.files_sent = true;
                    let client = self.client.clone();
                    let files = self.send_files.clone();
                    let dev_name = self.selected_device_name.clone();
                    let notify = self.preferences.notifications_enabled;

                    // Find the peer ID for the selected device
                    let peer_id = self
                        .state
                        .devices
                        .iter()
                        .find(|dev| dev.name == dev_name)
                        .map(|dev| dev.id.clone())
                        .unwrap_or_default();

                    let file_count = files.len();

                    tasks.push(task::future(async move {
                        let result = send_files(&client, &peer_id, &files).await;
                        if notify && result.is_none() {
                            notify_files_sent(&dev_name, file_count);
                        }
                        Message::FilesSent(result)
                    }));
                }
            }
            Message::FilesSent(tx_status) => {
                // Once the files are sent:
                // 1. Set the send file status to the transfer status
                self.send_file_status = match tx_status {
                    Some(err_val) => err_val,
                    None => fl!("taildrop-files-sent"),
                };

                if !self.send_file_status.is_empty() {
                    if !self.send_files.is_empty() {
                        // 2. Clear the selected files that were just sent from the vector
                        self.send_files.clear();
                    }

                    // Create a task in a separate thread that clears the TailDrop status after a designated amount of time.
                    tasks.push(task::future(async move { Message::ClearTailDropStatus }));
                }
            }
            Message::FileChoosingCancelled => {
                return self.reopen_popup();
            }
            Message::RecieveFiles => {
                let client = self.client.clone();
                let download_dir = self
                    .preferences
                    .download_dir
                    .clone()
                    .unwrap_or_else(default_download_dir);

                let notify = self.preferences.notifications_enabled
                    && self.preferences.notify_on_incoming_files;

                tasks.push(task::future(async move {
                    match receive_files(&client, &download_dir).await {
                        Ok(names) => {
                            if notify {
                                notify_files_received(&download_dir);
                            }
                            Message::FilesRecieved(format!(
                                "Received {} file(s) in {download_dir}",
                                names.len()
                            ))
                        }
                        Err(e) => Message::FilesRecieved(e),
                    }
                }));
            }
            Message::FilesRecieved(rx_status) => {
                self.receive_file_status = rx_status;

                if !self.receive_file_status.is_empty() {
                    // The IPN bus signals new TailDrop files but not inbox
                    // clears, so refetch state to update waiting_files.
                    tasks.push(task::future(async move { Message::IpnEvent }));
                    // Clear the TailDrop status after a delay.
                    tasks.push(task::future(async move { Message::ClearTailDropStatus }));
                }
            }
            Message::ClearTailDropStatus => {
                if !self.receive_file_status.is_empty() {
                    tasks.push(task::future(async move {
                        clear_status(STATUS_CLEAR_TIME).await;
                        Message::FilesRecieved(String::new())
                    }));
                } else if !self.send_file_status.is_empty() || self.files_sent {
                    self.selected_device_idx = Some(0);
                    self.selected_device_name = fl!("select-default");
                    tasks.push(task::future(async move {
                        clear_status(STATUS_CLEAR_TIME).await;
                        Message::FilesRecieved(String::new())
                    }));
                }
            }
            Message::ExitNodeSelected(exit_node) => {
                if !self.state.is_exit_node {
                    self.sel_exit_node_idx = Some(exit_node);
                    let client = self.client.clone();

                    let node_ip = if exit_node == 0 {
                        String::new()
                    } else {
                        self.state
                            .exit_node_options
                            .get(exit_node - 1)
                            .and_then(|dev| dev.tailscale_ips.first())
                            .cloned()
                            .unwrap_or_default()
                    };

                    update_config(self.config.clone(), "exit-node", exit_node);

                    tasks.push(task::future(async move {
                        let _ = set_exit_node(&client, &node_ip).await;
                        Message::ActionCompleted(Ok(()))
                    }));
                }
            }
            Message::AllowExitNodeLanAccess(allow) => {
                if self.state.is_exit_node {
                    let client = self.client.clone();
                    update_config(self.config.clone(), "allow-lan", allow);
                    tasks.push(task::future(async move {
                        let _ = set_exit_node_allow_lan(&client, allow).await;
                        Message::ActionCompleted(Ok(()))
                    }));
                }
            }
            Message::UpdateIsExitNode(enable) => {
                if self.sel_exit_node_idx == Some(0) || self.sel_exit_node_idx.is_none() {
                    let client = self.client.clone();
                    tasks.push(task::future(async move {
                        let _ = set_advertise_exit_node(client.clone(), enable).await;
                        Message::ActionCompleted(Ok(()))
                    }));
                }
            }
            Message::SelectDeviceDetail(idx) => {
                self.selected_device_detail_idx = if self.selected_device_detail_idx == Some(idx) {
                    None
                } else {
                    Some(idx)
                };
                self.ping_result = None;
            }
            Message::PingDevice(ip) => {
                self.ping_in_progress = true;
                let client = self.client.clone();
                tasks.push(task::future(async move {
                    match ping_device(&client, &ip).await {
                        Ok(ping_reply) => Message::PingCompleted(Ok(ping_reply)),
                        Err(e) => Message::PingCompleted(Err(e.to_string())),
                    }
                }));
            }
            Message::PingCompleted(result) => {
                self.ping_in_progress = false;
                self.ping_result = result.ok();
            }
            Message::CopyToClipboard(val) => {
                let _ = copy_to_clipboard(&val);
            }
            Message::SubnetInput(val) => {
                self.subnet_input = val;
            }
            Message::AddSubnet => {
                if !self.subnet_input.is_empty() {
                    let mut routes = self.state.advertised_routes.clone();
                    routes.push(self.subnet_input.clone());
                    self.subnet_input.clear();
                    let client = self.client.clone();
                    tasks.push(task::future(async move {
                        let _ = set_advertised_routes(&client, routes).await;
                        Message::ActionCompleted(Ok(()))
                    }));
                }
            }
            Message::RemoveSubnet(idx) => {
                if idx < self.state.advertised_routes.len() {
                    let mut routes = self.state.advertised_routes.clone();
                    routes.remove(idx);
                    let client = self.client.clone();
                    tasks.push(task::future(async move {
                        let _ = set_advertised_routes(&client, routes).await;
                        Message::ActionCompleted(Ok(()))
                    }));
                }
            }
            Message::SetAutoConnect(val) => {
                self.preferences.auto_connect = val;
                update_config(self.config.clone(), "auto-connect", val);
            }
            Message::SetNotificationsEnabled(val) => {
                self.preferences.notifications_enabled = val;
                update_config(self.config.clone(), "notifications-enabled", val);
            }
            Message::SetNotifyConnection(val) => {
                self.preferences.notify_on_connection_change = val;
                update_config(self.config.clone(), "notify-connection", val);
            }
            Message::SetNotifyFiles(val) => {
                self.preferences.notify_on_incoming_files = val;
                update_config(self.config.clone(), "notify-files", val);
            }
            Message::SetNotifyDevice(val) => {
                self.preferences.notify_on_new_device = val;
                update_config(self.config.clone(), "notify-device", val);
            }
            Message::SetIconStyle(dynamic) => {
                self.preferences.icon_style = if dynamic {
                    "dynamic".to_string()
                } else {
                    "static".to_string()
                };
                update_config(
                    self.config.clone(),
                    "icon-style",
                    self.preferences.icon_style.clone(),
                );
            }
            Message::ChooseDownloadDir => {
                tasks.push(task::future(async move {
                    let title = fl!("dir-chooser-title");
                    let dialog = file_chooser::open::Dialog::new().title(title);
                    match dialog.open_folders().await {
                        Ok(response) => Message::DownloadDirSelected(response.urls().to_vec()),
                        Err(_) => Message::DownloadDirCancelled,
                    }
                }));
            }
            Message::DownloadDirSelected(urls) => {
                if let Some(path) = urls
                    .into_iter()
                    .next()
                    .and_then(|url| url.to_file_path().ok())
                    .and_then(|p| p.to_str().map(str::to_string))
                {
                    self.preferences.download_dir = Some(path.clone());
                    update_config(self.config.clone(), "download-dir", path);
                }
                return self.reopen_popup();
            }
            Message::DownloadDirCancelled => return self.reopen_popup(),
            Message::ActionCompleted(result) => {
                if let Err(e) = result {
                    eprintln!("Tailscale action failed: {e}");
                }
            }
        }
        if tasks.is_empty() {
            Task::none()
        } else {
            Task::batch(tasks)
        }
    }

    // Libcosmic's view function
    fn view(&self) -> Element<'_, Self::Message> {
        self.core
            .applet
            // Set the icon button to the Tailscale icon (labeled as flatpak name) defined during installation.
            .icon_button("com.bhh32.gui-scale-applet")
            .on_press(Message::TogglePopup)
            .into()
    }

    // Libcosmic's applet view_window function
    fn view_window(&self, _id: Id) -> Element<'_, Self::Message> {
        let space = spacing();

        let tab_bar = padded_control(
            row![
                tab_button(
                    "network-vpn-symbolic",
                    fl!("tab-status"),
                    Tab::Status,
                    self.active_tab
                ),
                tab_button(
                    "send-to-symbolic",
                    fl!("tab-taildrop"),
                    Tab::TailDrop,
                    self.active_tab
                ),
                tab_button(
                    "computer-symbolic",
                    fl!("tab-devices"),
                    Tab::Devices,
                    self.active_tab
                ),
                tab_button(
                    "preferences-system-symbolic",
                    fl!("tab-settings"),
                    Tab::Settings,
                    self.active_tab
                ),
            ]
            .spacing(space.space_xxs),
        );

        let content: Element<'_, Message> = match self.active_tab {
            Tab::Status => self.view_status_tab(),
            Tab::TailDrop => self.view_taildrop_tab(),
            Tab::Devices => self.view_devices_tab(),
            Tab::Settings => self.view_settings_tab(),
        };

        // `padded_control` pads [space_xxs, space_m], which leaves the bottom
        // edge visibly tighter than the sides. Pad the sides and bottom
        // equally, keeping only the top tight against the tab bar.
        let content = container(content).width(Length::Fill).padding(Padding {
            top: f32::from(space.space_xxs),
            right: f32::from(space.space_m),
            bottom: f32::from(space.space_m),
            left: f32::from(space.space_m),
        });

        let body = column![tab_bar, scrollable(content)].spacing(space.space_xxs);

        self.core.applet.popup_container(body).into()
    }
}

/// Popup bounds. Width is pinned to the value `applet::popup_container`
/// autosizes to, so the positioner and the container agree.
fn popup_size_limits() -> Limits {
    Limits::NONE
        .min_width(1.0)
        .min_height(1.0)
        .max_width(POPUP_WIDTH)
        .max_height(POPUP_MAX_HEIGHT)
}

/// Spacing tokens from the active COSMIC theme, so padding and gaps track the
/// system scale instead of the hardcoded 2/3/4/5/6/8/10/16 values this file
/// used to mix.
fn spacing() -> cosmic::cosmic_theme::Spacing {
    cosmic::theme::active().cosmic().spacing
}

/// Width of the label column in a device's detail block.
const DETAIL_LABEL_WIDTH: f32 = 76.0;

/// A key/value line inside an expanded device. Uses the caption scale so the
/// detail block reads as secondary to the device name above it.
fn detail_row(label: String, value: String) -> Element<'static, Message> {
    row![
        text::caption(label)
            .class(dimmed_text())
            .width(Length::Fixed(DETAIL_LABEL_WIDTH)),
        text::caption(value)
            .width(Length::Fill)
            .wrapping(Wrapping::WordOrGlyph),
    ]
    .spacing(spacing().space_xxs)
    .into()
}

/// A detail line whose value can be copied, matching the official Tailscale
/// client where the MagicDNS name and both addresses are each copyable rather
/// than only the IPv4.
///
/// The value gets its own full-width line under the label. Beside a fixed label
/// column there is not enough room at the applet width for an IPv6 address or a
/// MagicDNS name plus a button, and the text painted over the button rather
/// than shrinking. `Wrapping::WordOrGlyph` is the backstop: an address has no
/// spaces to break on, so without glyph wrapping an over-long value would
/// overflow its bounds again rather than wrap.
fn copyable_detail_row(label: String, value: String) -> Element<'static, Message> {
    column![
        text::caption(label).class(dimmed_text()),
        row![
            text::caption(value.clone())
                .width(Length::Fill)
                .wrapping(Wrapping::WordOrGlyph),
            button::icon(icon::from_name("edit-copy-symbolic"))
                .icon_size(12)
                .on_press(Message::CopyToClipboard(value))
                .tooltip(fl!("copy-tooltip")),
        ]
        .spacing(spacing().space_xxs)
        .align_y(Alignment::Center),
    ]
    .width(Length::Fill)
    .into()
}

/// Muted foreground for offline peers.
///
/// The offline glyph alone is a small mark on an already small icon; dimming
/// the whole row carries the state at a glance and does not depend on picking
/// it out. Colour is not the only cue — the icon still differs, and offline
/// peers additionally show a "last seen" line.
fn dimmed_text() -> cosmic::theme::Text {
    let mut color = cosmic::iced::Color::from(cosmic::theme::active().cosmic().on_bg_color());
    color.a *= 0.5;
    cosmic::theme::Text::Color(color)
}

/// A single line of secondary status text (queued files, ping results, errors).
fn status_line(message: String) -> Element<'static, Message> {
    text::caption(message).into()
}

/// A settings row whose control is too wide to sit beside its label.
///
/// `settings::item` pushes its control hard right with a `Fill` spacer and
/// leaves it at its natural size, so anything long (account names, IPv6
/// addresses, device lists) overflowed the popup while anything short (an exit
/// node list containing only "None") collapsed to a stub. Stacking the label
/// above a full-width control gives every one of them the same footprint.
fn stacked_item<'a>(
    label: String,
    control: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    column![text::body(label), control.into()]
        .spacing(spacing().space_xxs)
        .width(Length::Fill)
        .into()
}

/// A read-only value with a copy button, used for the IPv4/IPv6 rows.
fn copyable_value(value: &str) -> Element<'static, Message> {
    row![
        text::body(value.to_string()).width(Length::Fill),
        button::icon(icon::from_name("edit-copy-symbolic"))
            .on_press(Message::CopyToClipboard(value.to_string()))
            .tooltip(fl!("copy-tooltip")),
    ]
    .spacing(spacing().space_xxs)
    .align_y(Alignment::Center)
    .into()
}

fn tab_button(
    icon_name: &'static str,
    tooltip: String,
    tab: Tab,
    active: Tab,
) -> Element<'static, Message> {
    let btn = button::icon(icon::from_name(icon_name)).on_press(Message::TabSelected(tab));
    let btn = if tab == active {
        btn.class(cosmic::theme::Button::Suggested)
    } else {
        btn
    };
    btn.tooltip(tooltip).into()
}

/// Replace the home prefix with `~` so long download paths fit the popup width.
fn abbreviate_home(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && path.starts_with(&home) => {
            format!("~{}", &path[home.len()..])
        }
        _ => path.to_string(),
    }
}

impl Window {
    fn reopen_popup(&mut self) -> Task<Action<Message>> {
        let new_id = Id::unique();
        self.popup.replace(new_id);
        let mut popup_settings = self.core.applet.get_popup_settings(
            self.core.main_window_id().unwrap(),
            new_id,
            None,
            None,
            None,
        );
        popup_settings.positioner.size_limits = popup_size_limits();
        get_popup(popup_settings)
    }
    /// Stack the sections of a tab with consistent gaps.
    ///
    /// Every tab returns sections built with `settings::section()`, which
    /// renders a heading above a card. Routing all four tabs through this one
    /// function is what keeps their width, padding and background identical.
    fn tab_sections(sections: Vec<Element<'_, Message>>) -> Element<'_, Message> {
        let mut stacked = column![].spacing(spacing().space_s).width(Length::Fill);
        for section in sections {
            stacked = stacked.push(section);
        }
        stacked.into()
    }

    fn view_status_tab(&self) -> Element<'_, Message> {
        let state = &self.state;
        let space = spacing();
        let sel_acct_idx = state.accounts.iter().position(|acct| acct.is_current);

        let conn_status = if state.connected {
            fl!("status-connected")
        } else {
            fl!("status-disconnected")
        };

        // Connection: who you are, and whether you are on the tailnet.
        let connection = settings::section()
            .title(fl!("status-section-connection"))
            .add(settings::item(
                fl!("status-connect-toggle"),
                toggler(state.connected).on_toggle(Message::ConnectDisconnect),
            ))
            .add(settings::item(
                fl!("status-connection"),
                text::body(conn_status),
            ))
            .add(stacked_item(
                fl!("status-account"),
                dropdown(&self.acct_names, sel_acct_idx, Message::SwitchAccount)
                    .width(Length::Fill),
            ))
            // Standalone button: giving it a settings::item label repeated the
            // word "New login" on both sides of the row.
            .add(
                button::standard(fl!("status-new-login"))
                    .width(Length::Fill)
                    .on_press(Message::LoginNewAccount),
            )
            // Stacked because an IPv6 address plus a copy button does not fit
            // beside its label at the applet width.
            .add(stacked_item(
                fl!("status-ipv4"),
                copyable_value(&state.ip_v4),
            ))
            .add(stacked_item(
                fl!("status-ipv6"),
                copyable_value(&state.ip_v6),
            ));

        // Network: tailnet-wide toggles. Exit-node selection lives here as a
        // single dropdown; it used to be a per-device button on the Devices
        // tab while this list of names sat unused.
        let network = settings::section()
            .title(fl!("status-section-network"))
            .add(settings::item(
                fl!("status-enable-ssh"),
                toggler(state.ssh_enabled).on_toggle(Message::EnableSSH),
            ))
            .add(settings::item(
                fl!("status-accept-routes"),
                toggler(state.accept_routes).on_toggle(Message::AcceptRoutes),
            ))
            .add(settings::item(
                fl!("status-magic-dns"),
                toggler(state.magic_dns).on_toggle(Message::ToggleMagicDns),
            ))
            .add(settings::item(
                fl!("status-magic-dns-suffix"),
                text::body(if state.dns_suffix.is_empty() {
                    "—".to_string()
                } else {
                    state.dns_suffix.clone()
                }),
            ))
            .add(stacked_item(
                fl!("status-exit-node"),
                dropdown(
                    self.exit_node_names.as_slice(),
                    self.sel_exit_node_idx,
                    Message::ExitNodeSelected,
                )
                .width(Length::Fill),
            ))
            .add(settings::item(
                fl!("status-advertise-exit"),
                toggler(state.is_exit_node).on_toggle(Message::UpdateIsExitNode),
            ))
            .add(settings::item(
                fl!("status-allow-lan-access"),
                toggler(state.exit_node_allow_lan).on_toggle(Message::AllowExitNodeLanAccess),
            ));

        // Subnets: previously rendered outside the card, on a bare background.
        let mut subnets = settings::section().title(fl!("subnets-title"));

        if state.advertised_routes.is_empty() {
            subnets = subnets.add(status_line(fl!("subnets-no-routes")));
        } else {
            for (idx, route) in state.advertised_routes.iter().enumerate() {
                subnets = subnets.add(settings::item(
                    route.clone(),
                    button::destructive(fl!("subnets-remove")).on_press(Message::RemoveSubnet(idx)),
                ));
            }
        }

        subnets = subnets.add(
            row![
                text_input(fl!("subnets-cidr-placeholder"), &self.subnet_input)
                    .on_input(Message::SubnetInput)
                    .width(Length::Fill),
                button::suggested(fl!("subnets-add")).on_press(Message::AddSubnet),
            ]
            .spacing(space.space_xs)
            .align_y(Alignment::Center),
        );

        Self::tab_sections(vec![connection.into(), network.into(), subnets.into()])
    }

    fn view_taildrop_tab(&self) -> Element<'_, Message> {
        let space = spacing();

        let mut send = settings::section()
            .title(fl!("taildrop-send-title"))
            .add(stacked_item(
                fl!("taildrop-send-to"),
                dropdown(
                    &self.state.device_names,
                    self.selected_device_idx,
                    Message::DeviceSelected,
                )
                .width(Length::Fill),
            ));

        if !self.send_files.is_empty() {
            let mut queued = column![text::caption(fl!("taildrop-files-queued"))]
                .spacing(space.space_xxxs)
                .width(Length::Fill);
            for path in &self.send_files {
                queued = queued.push(text::caption(abbreviate_home(path)));
            }
            send = send.add(queued);
        }

        send = send.add(
            row![
                button::standard(fl!("taildrop-choose-files")).on_press(Message::ChooseFiles),
                button::suggested(fl!("taildrop-send")).on_press(Message::SendFiles),
            ]
            .spacing(space.space_xs),
        );

        if !self.send_file_status.is_empty() {
            send = send.add(status_line(self.send_file_status.clone()));
        }

        let mut receive = settings::section().title(fl!("taildrop-receive-title"));

        if self.state.waiting_files.is_empty() {
            receive = receive.add(status_line(fl!("taildrop-no-incoming")));
        } else {
            for file in &self.state.waiting_files {
                receive = receive.add(settings::item(
                    file.name.clone(),
                    text::caption(format_bytes(file.size)),
                ));
            }
            receive = receive
                .add(button::suggested(fl!("taildrop-receive")).on_press(Message::RecieveFiles));
        }

        if !self.receive_file_status.is_empty() {
            receive = receive.add(status_line(self.receive_file_status.clone()));
        }

        Self::tab_sections(vec![send.into(), receive.into()])
    }

    fn view_devices_tab(&self) -> Element<'_, Message> {
        let space = spacing();
        let mut peers = settings::section().title(fl!("devices-title"));

        if self.state.devices.is_empty() {
            return Self::tab_sections(vec![peers.add(status_line(fl!("devices-none"))).into()]);
        }

        for (idx, dev) in self.state.devices.iter().enumerate() {
            let expanded = self.selected_device_detail_idx == Some(idx);

            // Online state is an icon rather than the ●/○ glyphs the list used
            // before, which read as radio buttons against a row that is really
            // a disclosure toggle. At 12px the offline glyph — a small cross on
            // an already small person icon — was near-invisible, so it is
            // larger here and paired with a dimmed row.
            let dot = icon::from_name(if dev.online {
                "user-available-symbolic"
            } else {
                "user-offline-symbolic"
            })
            .size(16);

            let name = if dev.is_self {
                format!("{} ({})", dev.name, fl!("devices-self"))
            } else {
                dev.name.clone()
            };

            let name = if dev.online {
                text::body(name)
            } else {
                text::body(name).class(dimmed_text())
            };

            let chevron = icon::from_name(if expanded {
                "go-up-symbolic"
            } else {
                "go-down-symbolic"
            })
            .size(12);

            peers = peers.add(
                menu_button(
                    row![dot, name.width(Length::Fill), chevron]
                        .spacing(space.space_xs)
                        .align_y(Alignment::Center),
                )
                .on_press(Message::SelectDeviceDetail(idx)),
            );

            if expanded {
                peers = peers.add(self.device_detail(dev));
            }
        }

        Self::tab_sections(vec![peers.into()])
    }

    /// The expanded body under a device row.
    fn device_detail(&self, dev: &DeviceInfo) -> Element<'_, Message> {
        let space = spacing();
        let mut detail = column![]
            .spacing(space.space_xxxs)
            .padding([0, 0, space.space_xxs, space.space_m])
            .width(Length::Fill);

        // MagicDNS name and both addresses are individually copyable, as in the
        // official client. This replaces the single "Copy IP" action button,
        // which could only ever copy the IPv4.
        if let Some(ipv4) = dev.tailscale_ips.first() {
            detail = detail.push(copyable_detail_row(fl!("status-ipv4"), ipv4.clone()));
        }
        if let Some(ipv6) = dev.tailscale_ips.get(1) {
            detail = detail.push(copyable_detail_row(fl!("status-ipv6"), ipv6.clone()));
        }
        if !dev.dns_name.is_empty() {
            detail = detail.push(copyable_detail_row(
                fl!("devices-dns"),
                dev.dns_name.clone(),
            ));
        }
        if !dev.os.is_empty() {
            detail = detail.push(detail_row(fl!("devices-os"), dev.os.clone()));
        }
        if !dev.relay.is_empty() {
            detail = detail.push(detail_row(fl!("devices-relay"), dev.relay.clone()));
        }
        if !dev.tags.is_empty() {
            detail = detail.push(detail_row(fl!("devices-tags"), dev.tags.join(", ")));
        }
        detail = detail.push(detail_row(fl!("devices-rx"), format_bytes(dev.rx_bytes)));
        detail = detail.push(detail_row(fl!("devices-tx"), format_bytes(dev.tx_bytes)));
        if !dev.online && !dev.last_seen.is_empty() {
            detail = detail.push(detail_row(fl!("devices-last-seen"), dev.last_seen.clone()));
        }

        // No exit-node button here: that is a single dropdown on the Status tab
        // now, so one setting has one control. No "Copy IP" either — each
        // address and the MagicDNS name carry their own copy button above.
        if !dev.is_self {
            if let Some(ip) = dev.tailscale_ips.first() {
                detail = detail.push(
                    row![
                        button::standard(fl!("devices-ping"))
                            .on_press(Message::PingDevice(ip.clone()))
                    ]
                    .spacing(space.space_xs),
                );
            }
        }

        if self.ping_in_progress {
            detail = detail.push(status_line(fl!("devices-pinging")));
        } else if let Some(ref result) = self.ping_result {
            let line = if result.err.is_empty() {
                format!(
                    "{}: {:.1} ms ({})",
                    fl!("devices-ping-result"),
                    result.latency_seconds * 1000.0,
                    if result.is_direct {
                        fl!("devices-direct")
                    } else {
                        fl!("devices-relayed")
                    }
                )
            } else {
                format!("{}: {}", fl!("devices-ping-error"), result.err)
            };
            detail = detail.push(status_line(line));
        }

        detail.into()
    }

    fn view_settings_tab(&self) -> Element<'_, Message> {
        let prefs = &self.preferences;
        let download_dir = prefs
            .download_dir
            .clone()
            .unwrap_or_else(default_download_dir);

        let behaviour = settings::section()
            .title(fl!("tab-settings"))
            .add(settings::item(
                fl!("settings-auto-connect"),
                toggler(prefs.auto_connect).on_toggle(Message::SetAutoConnect),
            ))
            .add(settings::item(
                fl!("settings-icon-dynamic"),
                toggler(prefs.icon_style == "dynamic").on_toggle(Message::SetIconStyle),
            ))
            .add(settings::item(
                fl!("settings-notifications"),
                toggler(prefs.notifications_enabled).on_toggle(Message::SetNotificationsEnabled),
            ))
            .add(settings::item(
                fl!("settings-notify-connection"),
                toggler(prefs.notify_on_connection_change).on_toggle(Message::SetNotifyConnection),
            ))
            .add(settings::item(
                fl!("settings-notify-files"),
                toggler(prefs.notify_on_incoming_files).on_toggle(Message::SetNotifyFiles),
            ))
            .add(settings::item(
                fl!("settings-notify-device"),
                toggler(prefs.notify_on_new_device).on_toggle(Message::SetNotifyDevice),
            ))
            // Stacked: the path and a "Change…" button do not fit beside the
            // label. Before the UI pass this was a Length::Fill text inside a
            // row pinned to 1024px, so it laid out past the popup edge and the
            // row showed only the button.
            .add(stacked_item(
                fl!("settings-download-dir"),
                row![
                    text::caption(abbreviate_home(&download_dir)).width(Length::Fill),
                    button::standard(fl!("settings-change")).on_press(Message::ChooseDownloadDir),
                ]
                .spacing(spacing().space_xs)
                .align_y(Alignment::Center),
            ));

        Self::tab_sections(vec![behaviour.into()])
    }
}
