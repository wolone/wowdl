#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
mod windows {
    use anyhow::{Context as _, Result, ensure};
    use cascette_formats::config::CdnConfig as ArchiveConfig;
    use cascette_import::{ImportProvider, WagoProvider, types::BuildInfo};
    use cascette_installation::mirror::{COMMUNITY_MIRRORS, MirrorConfig};
    use cascette_installation::product::{
        ProductMetadata, build_install_config, build_key_provider, fetch_keyring,
        resolve_product_metadata,
    };
    use cascette_installation::{InstallPipeline, ProgressEvent, checkpoint::Checkpoint};
    use cascette_protocol::{
        CdnClient, CdnConfig, CdnEndpoint, ClientConfig, ContentType, Region, RibbitTactClient,
    };
    use gpui::{
        App, Application, Bounds, Context, Div, PathPromptOptions, SharedString, Stateful, Window,
        WindowBounds, WindowOptions, div, prelude::*, px, relative, rgb, size,
    };
    use std::{
        collections::{HashMap, HashSet},
        path::PathBuf,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };
    use tokio_util::sync::CancellationToken;

    const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
    const RELEASES_URL: &str = "https://github.com/wolone/wowdl/releases";
    const FORUM_URL: &str = "https://uiwow.com";

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    enum UpdateStatus {
        #[default]
        Idle,
        Checking,
        Current,
        NoRelease,
        Available(String),
        Failed,
    }

    fn release_status(current: &str, releases: &serde_json::Value) -> Result<UpdateStatus> {
        let current = semver::Version::parse(current)?;
        let releases = releases.as_array().context("无效的发布列表")?;
        let latest = releases
            .iter()
            .filter(|release| release["draft"].as_bool() != Some(true))
            .filter_map(|release| release["tag_name"].as_str())
            .filter_map(|tag| {
                tag.strip_prefix("wowdl-v")
                    .or_else(|| tag.strip_prefix('v'))
            })
            .filter_map(|version| semver::Version::parse(version).ok())
            .max();

        Ok(match latest {
            Some(version) if version > current => UpdateStatus::Available(version.to_string()),
            Some(_) => UpdateStatus::Current,
            None => UpdateStatus::NoRelease,
        })
    }

    async fn check_for_update() -> Result<UpdateStatus> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let response = reqwest::Client::builder()
            .user_agent(concat!("WOWDL/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(10))
            .build()?
            .get("https://api.github.com/repos/wolone/wowdl/releases?per_page=30")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        release_status(APP_VERSION, &serde_json::from_slice(&response)?)
    }

    const PRODUCTS: [(&str, &str, &str); 3] = [
        ("正式服", "wow", "_retail_"),
        ("怀旧服", "wow_classic", "_classic_"),
        ("经典旧世", "wow_classic_era", "_classic_era_"),
    ];
    const REGIONS: [(&str, Region); 5] = [
        ("中国", Region::CN),
        ("美洲", Region::US),
        ("欧洲", Region::EU),
        ("韩国", Region::KR),
        ("台湾", Region::TW),
    ];
    const LOCALES: [&str; 5] = ["zhCN", "zhTW", "enUS", "koKR", "deDE"];

    #[derive(Clone)]
    struct Progress {
        running: bool,
        complete: bool,
        message: String,
        version: String,
        destination: String,
        bytes: u64,
        total: u64,
        sample_at: Instant,
        sample_bytes: u64,
        speed_bps: f64,
    }

    impl Default for Progress {
        fn default() -> Self {
            Self {
                running: false,
                complete: false,
                message: "请选择下载目录".into(),
                version: String::new(),
                destination: String::new(),
                bytes: 0,
                total: 0,
                sample_at: Instant::now(),
                sample_bytes: 0,
                speed_bps: 0.0,
            }
        }
    }

    impl Progress {
        fn event(&mut self, event: ProgressEvent) {
            match event {
                ProgressEvent::MetadataResolving { .. } => {
                    self.message = "正在解析版本清单…".into()
                }
                ProgressEvent::ManifestDownloading { manifest_type } => {
                    self.message = format!("正在获取 {manifest_type}…");
                }
                ProgressEvent::MetadataResolved { total_bytes, .. } => {
                    self.total = total_bytes;
                    self.message = "正在准备下载…".into();
                }
                ProgressEvent::ArchiveIndexDownloading { index, total } => {
                    self.message = format!("正在下载索引 {}/{}", index + 1, total);
                }
                ProgressEvent::FileDownloading { .. } => {
                    self.message = "正在下载客户端文件…".into()
                }
                ProgressEvent::FileComplete { bytes, .. } => {
                    self.bytes = self.bytes.saturating_add(bytes);
                }
                ProgressEvent::FileFailed { error, .. } => {
                    self.message = format!("文件下载失败：{error}")
                }
                ProgressEvent::LayoutWritten => self.message = "正在完成安装布局…".into(),
                _ => {}
            }
        }

        fn tick(&mut self) {
            let elapsed = self.sample_at.elapsed().as_secs_f64();
            if elapsed >= 1.0 {
                let delta = self.bytes.saturating_sub(self.sample_bytes);
                let raw = delta as f64 / elapsed;
                self.speed_bps = if self.speed_bps == 0.0 {
                    raw
                } else {
                    self.speed_bps * 0.5 + raw * 0.5
                };
                self.sample_bytes = self.bytes;
                self.sample_at = Instant::now();
            }
        }

        fn fraction(&self) -> f32 {
            if self.complete {
                1.0
            } else if self.total == 0 {
                0.0
            } else {
                (self.bytes as f64 / self.total as f64).min(1.0) as f32
            }
        }
    }

    type SharedProgress = Arc<Mutex<Progress>>;

    fn update_state<T>(progress: &Arc<Mutex<T>>, update: impl FnOnce(&mut T)) {
        update(&mut progress.lock().unwrap_or_else(|error| error.into_inner()));
    }

    fn snapshot<T: Clone>(progress: &Arc<Mutex<T>>) -> T {
        progress
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    const VERSION_PAGE: usize = 8;

    fn config_hash(value: &str) -> bool {
        value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
    }

    fn version_series(version: &str) -> String {
        version.split('.').take(2).collect::<Vec<_>>().join(".")
    }

    fn downloadable_build(build: &BuildInfo) -> bool {
        build.build != 0
            && build
                .metadata
                .get("is_bgdl")
                .is_some_and(|value| value == "false")
            && ["build_config", "cdn_config"].iter().all(|key| {
                build
                    .metadata
                    .get(*key)
                    .is_some_and(|value| config_hash(value))
            })
    }

    async fn load_history() -> Result<HashMap<String, Vec<BuildInfo>>> {
        let provider = WagoProvider::new(std::env::temp_dir().join("wowdl-build-cache"))?;
        let mut history: HashMap<String, Vec<BuildInfo>> = HashMap::new();
        let mut seen = HashSet::new();
        for build in provider.get_builds("").await? {
            if downloadable_build(&build)
                && PRODUCTS
                    .iter()
                    .any(|(_, product, _)| *product == build.product)
                && seen.insert((
                    build.product.clone(),
                    build.version.clone(),
                    build.metadata["build_config"].clone(),
                    build.metadata["cdn_config"].clone(),
                ))
            {
                history
                    .entry(build.product.clone())
                    .or_default()
                    .push(build);
            }
        }
        for builds in history.values_mut() {
            builds.sort_by_key(|build| std::cmp::Reverse(build.build));
        }
        Ok(history)
    }

    fn region_client(region: Region) -> Result<RibbitTactClient> {
        Ok(RibbitTactClient::new(ClientConfig {
            tact_https_url: region.tact_https_url().into(),
            tact_http_url: region.tact_http_url().into(),
            ribbit_url: format!("tcp://{}", region.ribbit_address()),
            ..ClientConfig::default()
        })?)
    }

    async fn latest_version(
        ribbit: &RibbitTactClient,
        product: &str,
        region: &str,
    ) -> Result<String> {
        let versions = ribbit
            .query(&format!("v1/products/{product}/versions"))
            .await?;
        let row = versions
            .rows()
            .iter()
            .find(|row| {
                row.get_raw_by_name("Region", versions.schema())
                    .is_some_and(|value| value.eq_ignore_ascii_case(region))
            })
            .context("此客户端在所选地区没有可用版本")?;
        Ok(row
            .get_raw_by_name("VersionsName", versions.schema())
            .context("版本信息缺失")?
            .to_owned())
    }

    fn use_historical_build(
        metadata: &mut ProductMetadata,
        product: &str,
        build: BuildInfo,
    ) -> Result<()> {
        ensure!(
            build.product == product && downloadable_build(&build),
            "所选历史版本无效"
        );
        metadata.version_name = build.version;
        metadata.build_config = build.metadata["build_config"].clone();
        metadata.cdn_config = build.metadata["cdn_config"].clone();
        metadata.keyring_hash = None;
        metadata.endpoints = MirrorConfig {
            official: std::mem::take(&mut metadata.endpoints),
            use_community_mirrors: true,
            is_historic: true,
        }
        .build_endpoint_list(&metadata.cdn_path);
        Ok(())
    }

    #[derive(Clone)]
    struct LineResult {
        host: String,
        speed_mib: Option<f64>,
        message: String,
    }

    #[derive(Clone, Default)]
    struct LineTest {
        running: bool,
        message: String,
        results: Vec<LineResult>,
    }

    const ROUTES: [(&str, &str); 5] = [
        ("自动", "auto"),
        ("官方优先", "official"),
        ("Archive", "archive.wow.tools"),
        ("Wago", "casc.wago.tools"),
        ("Arctium", "cdn.arctium.tools"),
    ];

    fn order_routes(endpoints: &mut [CdnEndpoint], route: &str) {
        endpoints.sort_by_key(|ep| match route {
            "auto" => false,
            "official" => COMMUNITY_MIRRORS.contains(&ep.host.as_str()),
            host => !ep.host.eq_ignore_ascii_case(host),
        });
    }

    async fn resolve_sources(
        product: &str,
        region: Region,
        historical: Option<BuildInfo>,
        all_routes: bool,
    ) -> Result<(Arc<CdnClient>, ProductMetadata)> {
        let ribbit = region_client(region)?;
        let code = region.to_string();
        latest_version(&ribbit, product, &code).await?;
        let cdn = Arc::new(CdnClient::new(
            ribbit.cache().clone(),
            CdnConfig::default(),
        )?);
        let mut metadata = tokio::time::timeout(
            Duration::from_secs(30),
            resolve_product_metadata(&ribbit, product, &code, None),
        )
        .await??;
        if let Some(build) = historical {
            use_historical_build(&mut metadata, product, build)?;
        } else if all_routes {
            metadata.endpoints = MirrorConfig {
                official: std::mem::take(&mut metadata.endpoints),
                use_community_mirrors: true,
                is_historic: false,
            }
            .build_endpoint_list(&metadata.cdn_path);
        }
        Ok((cdn, metadata))
    }

    async fn measure_lines(
        product: &str,
        region: Region,
        historical: Option<BuildInfo>,
        state: Arc<Mutex<LineTest>>,
    ) -> Result<()> {
        const SAMPLE: u64 = 1024 * 1024;
        let (cdn, metadata) = resolve_sources(product, region, historical, true).await?;
        ensure!(config_hash(&metadata.cdn_config), "CDNConfig 无效");
        let config_key = hex::decode(&metadata.cdn_config)?;
        let mut config = None;
        for endpoint in &metadata.endpoints {
            if let Ok(Ok(bytes)) = tokio::time::timeout(
                Duration::from_secs(5),
                cdn.download(endpoint, ContentType::Config, &config_key),
            )
            .await
            {
                config = Some(bytes);
                break;
            }
        }
        let config = config.context("各 CDN 均无法及时读取所选版本配置")?;
        let config = ArchiveConfig::parse(config.as_slice())
            .map_err(|error| anyhow::anyhow!("解析 CDN 配置失败：{error}"))?;
        let archive = config
            .archives()
            .into_iter()
            .filter(|entry| config_hash(&entry.content_key))
            .max_by_key(|entry| entry.index_size.unwrap_or(0))
            .context("本版本无可测速的归档")?;
        let key = hex::decode(archive.content_key)?;
        // Compare one sample per line sequentially, so competitors do not share bandwidth.
        let mut seen = HashSet::new();
        let candidates: Vec<_> = metadata
            .endpoints
            .iter()
            .filter(|ep| !COMMUNITY_MIRRORS.contains(&ep.host.as_str()))
            .take(3)
            .chain(
                metadata
                    .endpoints
                    .iter()
                    .filter(|ep| COMMUNITY_MIRRORS.contains(&ep.host.as_str())),
            )
            .filter(|ep| seen.insert(ep.host.clone()))
            .collect();
        ensure!(!candidates.is_empty(), "暂无可用 CDN 节点");
        for (index, ep) in candidates.iter().enumerate() {
            update_state(&state, |test| {
                test.message = format!("测速 {}/{}：{}", index + 1, candidates.len(), ep.host)
            });
            let started = Instant::now();
            let result = tokio::time::timeout(
                Duration::from_secs(12),
                cdn.download_range(ep, ContentType::Data, &key, 0, SAMPLE),
            )
            .await;
            let (speed_mib, message) = match result {
                Ok(Ok(data)) if data.len() as u64 == SAMPLE => {
                    let speed = data.len() as f64
                        / started.elapsed().as_secs_f64().max(0.001)
                        / (1024.0 * 1024.0);
                    (Some(speed), format!("{speed:.2} MiB/s"))
                }
                Ok(Ok(_)) => (None, "返回数据不完整".into()),
                Ok(Err(error)) => (None, format!("不可用：{error}")),
                Err(_) => (None, "超时".into()),
            };
            update_state(&state, |test| {
                test.results.push(LineResult {
                    host: ep.host.clone(),
                    speed_mib,
                    message,
                })
            });
        }
        Ok(())
    }

    async fn download(
        base: PathBuf,
        product: &'static str,
        subfolder: &'static str,
        region: Region,
        locale: &'static str,
        historical: Option<BuildInfo>,
        route: String,
        progress: SharedProgress,
    ) -> Result<String> {
        let all_routes = route != "auto" && route != "official";
        let (cdn, mut metadata) = resolve_sources(product, region, historical, all_routes).await?;
        order_routes(&mut metadata.endpoints, &route);
        let region = region.to_string();

        // Separate builds so resuming never silently overwrites a different version.
        ensure!(
            metadata.build_config.len() == 32
                && metadata
                    .build_config
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit()),
            "无效的 BuildConfig 哈希"
        );
        let version = &metadata.version_name;
        ensure!(
            !version.is_empty()
                && version.len() <= 40
                && version
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
                && version != "."
                && version != "..",
            "无效的版本名称"
        );
        let path = base
            .join(format!("{product}-{region}-{locale}"))
            .join(format!("{version}-{}", metadata.build_config));
        let install_path = path.to_str().context("下载路径不是有效的 Unicode")?;
        if let Some(checkpoint) = Checkpoint::read(&path).await? {
            ensure!(
                checkpoint.product == product
                    && checkpoint.build_config == metadata.build_config
                    && checkpoint.cdn_config == metadata.cdn_config,
                "此目录包含不同版本的断点记录，请选择另一下载目录"
            );
        }
        update_state(&progress, |state| {
            state.version = version.clone();
            state.destination = install_path.to_owned();
        });

        let keyring = match &metadata.keyring_hash {
            Some(hash) if !hash.is_empty() => fetch_keyring(&cdn, &metadata.endpoints, hash).await,
            _ => None,
        };
        let mut config = build_install_config(
            product,
            install_path,
            &metadata.cdn_path,
            metadata.endpoints.clone(),
            &region,
            locale,
            Some(metadata.build_config),
            Some(metadata.cdn_config),
            Some(subfolder.into()),
            None,
            None,
            Some("Windows"),
            Some("x86_64"),
        );
        config.key_store = Some(build_key_provider(keyring.as_ref()));

        let report = InstallPipeline::new(config)
            .run(cdn, metadata.endpoints, |event| {
                update_state(&progress, |state| state.event(event));
            })
            .await?;
        ensure!(
            report.failed == 0,
            "下载结束但有 {} 个文件失败，可重新开始继续下载",
            report.failed
        );
        update_state(&progress, |state| {
            state.complete = true;
            state.bytes = report.bytes_downloaded;
            state.total = report.bytes_downloaded;
        });
        Ok(format!(
            "下载完成 · {} 个文件，跳过 {} 个",
            report.downloaded, report.skipped
        ))
    }

    struct Downloader {
        product: usize,
        region: usize,
        locale: usize,
        directory: Option<PathBuf>,
        progress: SharedProgress,
        cancel: Option<CancellationToken>,
        history: HashMap<String, Vec<BuildInfo>>,
        history_loaded: bool,
        loading_versions: bool,
        current_version: String,
        version_status: String,
        selected_build: Option<BuildInfo>,
        route: String,
        update_status: UpdateStatus,
        line_test: Arc<Mutex<LineTest>>,
        series: Option<String>,
        page: usize,
    }

    impl Default for Downloader {
        fn default() -> Self {
            Self {
                product: 0,
                region: 0,
                locale: 0,
                directory: None,
                progress: Arc::new(Mutex::new(Progress::default())),
                cancel: None,
                history: HashMap::new(),
                history_loaded: false,
                loading_versions: false,
                current_version: "待查询".into(),
                version_status: "历史版本未加载".into(),
                selected_build: None,
                route: "auto".into(),
                update_status: UpdateStatus::default(),
                line_test: Arc::new(Mutex::new(LineTest::default())),
                series: None,
                page: 0,
            }
        }
    }

    impl Drop for Downloader {
        fn drop(&mut self) {
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
            }
        }
    }

    impl Downloader {
        fn check_update(&mut self, cx: &mut Context<Self>) {
            if self.update_status == UpdateStatus::Checking {
                return;
            }
            self.update_status = UpdateStatus::Checking;
            let (sender, receiver) = std::sync::mpsc::channel();
            if std::thread::Builder::new()
                .name("wowdl-update".into())
                .spawn(move || {
                    let status = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(anyhow::Error::from)
                        .and_then(|runtime| runtime.block_on(check_for_update()))
                        .unwrap_or(UpdateStatus::Failed);
                    let _ = sender.send(status);
                })
                .is_err()
            {
                self.update_status = UpdateStatus::Failed;
                cx.notify();
                return;
            }
            cx.notify();
            cx.spawn(async move |this, cx| {
                loop {
                    let status = match receiver.try_recv() {
                        Ok(status) => status,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => UpdateStatus::Failed,
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            cx.background_executor()
                                .timer(Duration::from_millis(100))
                                .await;
                            continue;
                        }
                    };
                    let _ = this.update(cx, |view, cx| {
                        view.update_status = status;
                        cx.notify();
                    });
                    break;
                }
            })
            .detach();
        }

        fn reset_routes(&mut self) {
            self.route = "auto".into();
            self.line_test = Arc::new(Mutex::new(LineTest::default()));
        }

        fn measure_speed(&mut self, cx: &mut Context<Self>) {
            if snapshot(&self.progress).running
                || snapshot(&self.line_test).running
                || self.loading_versions
            {
                return;
            }
            self.line_test = Arc::new(Mutex::new(LineTest {
                running: true,
                message: "正在解析所选版本的归档…".into(),
                ..LineTest::default()
            }));
            let product = PRODUCTS[self.product].1;
            let region = REGIONS[self.region].1;
            let historical = self.selected_build.clone();
            let worker_state = self.line_test.clone();
            let worker = std::thread::Builder::new()
                .name("wowdl-cdn-test".into())
                .spawn(move || {
                    let result = tokio::runtime::Runtime::new()
                        .map_err(anyhow::Error::from)
                        .and_then(|runtime| {
                            runtime.block_on(measure_lines(
                                product,
                                region,
                                historical,
                                worker_state.clone(),
                            ))
                        });
                    update_state(&worker_state, |state| {
                        state.running = false;
                        state.message = match result {
                            Ok(()) => "测速完成 · 每条线路 1 MiB".into(),
                            Err(error) => format!("测速失败：{error:#}"),
                        };
                    });
                });
            if let Err(error) = worker {
                update_state(&self.line_test, |state| {
                    state.running = false;
                    state.message = error.to_string();
                });
            }
            cx.notify();
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(250))
                        .await;
                    if !this
                        .update(cx, |view, cx| {
                            cx.notify();
                            snapshot(&view.line_test).running
                        })
                        .unwrap_or(false)
                    {
                        break;
                    }
                }
            })
            .detach();
        }

        fn load_versions(&mut self, cx: &mut Context<Self>, refresh: bool) {
            if self.loading_versions
                || snapshot(&self.progress).running
                || snapshot(&self.line_test).running
            {
                return;
            }
            self.loading_versions = true;
            self.current_version = "查询中…".into();
            self.version_status = "正在查询版本…".into();
            let fetch_history = refresh || !self.history_loaded;
            let product = PRODUCTS[self.product].1;
            let region = REGIONS[self.region].1;
            let (sender, receiver) = std::sync::mpsc::channel();
            let worker = std::thread::Builder::new()
                .name("wowdl-versions".into())
                .spawn(move || {
                    let result = tokio::runtime::Runtime::new()
                        .map_err(anyhow::Error::from)
                        .map(|runtime| {
                            runtime.block_on(async {
                                let live = async {
                                    let ribbit = region_client(region)?;
                                    latest_version(&ribbit, product, &region.to_string()).await
                                };
                                let history = async {
                                    if fetch_history {
                                        Some(load_history().await)
                                    } else {
                                        None
                                    }
                                };
                                tokio::join!(live, history)
                            })
                        });
                    let _ = sender.send(result);
                });
            if let Err(error) = worker {
                self.loading_versions = false;
                self.version_status = format!("版本查询启动失败：{error}");
                cx.notify();
                return;
            }
            cx.notify();
            cx.spawn(async move |this, cx| {
                loop {
                    match receiver.try_recv() {
                        Ok(result) => {
                            let _ = this.update(cx, |view, cx| {
                                view.loading_versions = false;
                                match result {
                                    Ok((live, historical)) => {
                                        view.current_version =
                                            live.unwrap_or_else(|_| "查询失败，下载时重试".into());
                                        match historical {
                                            Some(Ok(history)) => {
                                                view.history = history;
                                                view.history_loaded = true;
                                                view.selected_build = None;
                                                view.reset_routes();
                                                view.series = None;
                                                view.page = 0;
                                                view.version_status =
                                                    "已加载历史版本，历史 CDN 可能缺少资源".into();
                                            }
                                            Some(Err(error)) => {
                                                view.version_status =
                                                    format!("历史版本查询失败：{error:#}")
                                            }
                                            None => view.version_status = "已加载历史版本".into(),
                                        }
                                    }
                                    Err(error) => {
                                        view.version_status = format!("版本查询失败：{error:#}")
                                    }
                                }
                                cx.notify();
                            });
                            break;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            cx.background_executor()
                                .timer(Duration::from_millis(100))
                                .await;
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            let _ = this.update(cx, |view, cx| {
                                view.loading_versions = false;
                                view.version_status = "版本查询意外退出，请重试".into();
                                cx.notify();
                            });
                            break;
                        }
                    }
                }
            })
            .detach();
        }

        fn choose_directory(&mut self, cx: &mut Context<Self>) {
            if snapshot(&self.progress).running {
                return;
            }
            let paths = cx.prompt_for_paths(PathPromptOptions {
                files: false,
                directories: true,
                multiple: false,
                prompt: Some("选择客户端下载目录".into()),
            });
            cx.spawn(async move |this, cx| match paths.await {
                Ok(Ok(Some(paths))) => {
                    let _ = this.update(cx, |view, cx| {
                        if !snapshot(&view.progress).running {
                            view.directory = paths.into_iter().next();
                            update_state(&view.progress, |s| s.message = "准备下载".into());
                            cx.notify();
                        }
                    });
                }
                Ok(Err(error)) => {
                    let _ = this.update(cx, |view, cx| {
                        update_state(&view.progress, |s| {
                            s.message = format!("目录选择失败：{error}")
                        });
                        cx.notify();
                    });
                }
                _ => {}
            })
            .detach();
        }

        fn start(&mut self, cx: &mut Context<Self>) {
            if snapshot(&self.progress).running {
                return;
            }
            let Some(base) = self.directory.clone() else {
                return;
            };
            let (_, product, subfolder) = PRODUCTS[self.product];
            let (_, region) = REGIONS[self.region];
            let locale = LOCALES[self.locale];
            if self.loading_versions {
                return;
            }
            if snapshot(&self.line_test).running {
                return;
            }
            let route = self.route.clone();
            let historical = self.selected_build.clone();
            let cancel = CancellationToken::new();
            self.cancel = Some(cancel.clone());
            self.progress = Arc::new(Mutex::new(Progress {
                running: true,
                message: "正在查询可用版本…".into(),
                ..Progress::default()
            }));
            let progress = self.progress.clone();
            let worker_progress = progress.clone();

            // ponytail: one worker per download; add a persistent queue only if multiple jobs are needed.
            let worker = std::thread::Builder::new().name("wowdl".into()).spawn(move || {
            let result = tokio::runtime::Runtime::new().map_err(anyhow::Error::from)
                .and_then(|runtime| runtime.block_on(async {
                    tokio::select! {
                        _ = cancel.cancelled() => Ok("已取消，保留已下载数据，可继续下载".to_owned()),
                        result = download(base, product, subfolder, region, locale, historical, route, worker_progress.clone()) => result,
                    }
                }));
            update_state(&worker_progress, |state| {
                state.running = false;
                state.message = match result {
                    Ok(message) => message,
                    Err(error) => format!("下载失败：{error:#}"),
                };
            });
        });

            if let Err(error) = worker {
                update_state(&progress, |state| {
                    state.running = false;
                    state.message = format!("启动下载失败：{error}");
                });
            }
            cx.notify();

            // ponytail: poll the shared progress at 4 Hz, avoiding a task/event per file.
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(250))
                        .await;
                    let running = this
                        .update(cx, |view, cx| {
                            cx.notify();
                            update_state(&view.progress, |state| state.tick());
                            snapshot(&view.progress).running
                        })
                        .unwrap_or(false);
                    if !running {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    fn button(
        id: SharedString,
        label: impl Into<SharedString>,
        selected: bool,
        enabled: bool,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .px_4()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(rgb(if selected { 0x4a9ef0 } else { 0x32445d }))
            .bg(rgb(if selected { 0x254969 } else { 0x1a293c }))
            .text_color(rgb(if enabled { 0xf1f5f9 } else { 0x64748b }))
            .when(enabled, |element| {
                element
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(0x304966)))
            })
            .child(label.into())
    }

    fn caption(label: impl Into<SharedString>) -> Div {
        div()
            .text_xs()
            .text_color(rgb(0x91a2bb))
            .child(label.into())
    }

    fn section(label: impl Into<SharedString>) -> Div {
        div()
            .text_lg()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(rgb(0xf2f6fb))
            .child(label.into())
    }

    fn panel() -> Div {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .bg(rgb(0x141e2e))
            .border_1()
            .border_color(rgb(0x25354c))
            .rounded_lg()
    }

    impl Render for Downloader {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let state = snapshot(&self.progress);
            let line_test = snapshot(&self.line_test);
            let best_host = line_test
                .results
                .iter()
                .filter_map(|result| result.speed_mib.map(|speed| (result.host.clone(), speed)))
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(host, _)| host);
            let enabled = !state.running && !self.loading_versions && !line_test.running;
            let (edition, product, _) = PRODUCTS[self.product];
            let editions = ["RETAIL", "CLASSIC", "CLASSIC ERA"];
            let accent = [0x4ca9ef, 0xcda15f, 0x78b4c9][self.product];
            let builds = self.history.get(product).map(Vec::as_slice).unwrap_or(&[]);
            let mut series_list = Vec::new();
            for build in builds {
                let series = version_series(&build.version);
                if !series_list.contains(&series) {
                    series_list.push(series);
                }
            }
            let filtered: Vec<_> = builds
                .iter()
                .filter(|build| {
                    self.series
                        .as_ref()
                        .is_none_or(|series| *series == version_series(&build.version))
                })
                .collect();
            let pages = filtered.len().div_ceil(VERSION_PAGE).max(1);
            let page = self.page.min(pages - 1);
            let chosen = self
                .selected_build
                .as_ref()
                .map(|build| build.version.as_str())
                .unwrap_or(&self.current_version)
                .to_owned();
            let directory = self
                .directory
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "尚未选择下载目录".into());
            let mib = 1024.0 * 1024.0;
            let percent = state.fraction() * 100.0;
            let speed = if state.running && state.speed_bps > 1024.0 {
                let remaining =
                    (state.total.saturating_sub(state.bytes) as f64 / state.speed_bps) as u64;
                format!(
                    "{:.2} MiB/s · 剩余约 {}分{}秒",
                    state.speed_bps / mib,
                    remaining / 60,
                    remaining % 60
                )
            } else {
                "— MiB/s".into()
            };
            let ready = enabled && self.directory.is_some();

            let header = div()
                .flex_none()
                .h(px(62.))
                .px_5()
                .flex()
                .items_center()
                .justify_between()
                .border_b_1()
                .border_color(rgb(0x233248))
                .bg(rgb(0x111b2a))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .size(px(36.))
                                .rounded_md()
                                .bg(rgb(0x1367a3))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xl()
                                .font_weight(gpui::FontWeight::BOLD)
                                .child("W"),
                        )
                        .child(
                            div()
                                .text_xl()
                                .font_weight(gpui::FontWeight::BOLD)
                                .child("WOWDL"),
                        )
                        .child(
                            div()
                                .ml_4()
                                .text_sm()
                                .text_color(rgb(0x9db0c9))
                                .child("游戏库  /  客户端下载"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_4()
                        .child(caption(format!(
                            "{}  ·  {}",
                            REGIONS[self.region].0, LOCALES[self.locale]
                        )))
                        .child(
                            div()
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(rgb(0x203149))
                                .text_sm()
                                .child("Windows x64"),
                        ),
                );

            let update_status = match &self.update_status {
                UpdateStatus::Idle => "尚未检查更新".into(),
                UpdateStatus::Checking => "正在检查更新…".into(),
                UpdateStatus::Current => "已是最新版本".into(),
                UpdateStatus::NoRelease => "暂无已发布版本".into(),
                UpdateStatus::Available(version) => format!("发现新版本 v{version}"),
                UpdateStatus::Failed => "更新检查失败，请重试".into(),
            };
            let update_available = matches!(self.update_status, UpdateStatus::Available(_));
            let checking_update = self.update_status == UpdateStatus::Checking;

            let sidebar = div()
                .w(px(192.))
                .flex_none()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .bg(rgb(0x101925))
                .border_r_1()
                .border_color(rgb(0x263449))
                .child(
                    div()
                        .px_2()
                        .pt_3()
                        .pb_2()
                        .text_sm()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(rgb(0x9cb0cc))
                        .child("我的游戏"),
                )
                .children(PRODUCTS.iter().enumerate().map(|(index, (label, _, _))| {
                    let selected = self.product == index;
                    let icon_color = [0x4ca9ef, 0xcda15f, 0x78b4c9][index];
                    div()
                        .id(("product", index))
                        .flex()
                        .items_center()
                        .gap_3()
                        .px_2()
                        .py_3()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(if selected { 0x3278b2 } else { 0x101925 }))
                        .bg(rgb(if selected { 0x1b3450 } else { 0x101925 }))
                        .when(enabled, |element| {
                            element
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(0x22364e)))
                        })
                        .child(
                            div()
                                .size(px(36.))
                                .rounded_md()
                                .flex()
                                .items_center()
                                .justify_center()
                                .bg(rgb(0x25344a))
                                .text_color(rgb(icon_color))
                                .text_lg()
                                .font_weight(gpui::FontWeight::BOLD)
                                .child("W"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(*label),
                                )
                                .child(caption(editions[index])),
                        )
                        .on_click(cx.listener(move |view, _, _, cx| {
                            if !snapshot(&view.progress).running
                                && !view.loading_versions
                                && view.product != index
                            {
                                view.product = index;
                                view.reset_routes();
                                view.selected_build = None;
                                view.reset_routes();
                                view.series = None;
                                view.page = 0;
                                view.load_versions(cx, false);
                                cx.notify();
                            }
                        }))
                }))
                .child(div().flex_1())
                .child(
                    div()
                        .p_2()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .id("forum-link")
                                .text_sm()
                                .text_color(rgb(0x73b8f2))
                                .cursor_pointer()
                                .hover(|style| style.text_color(rgb(0xb5ddff)))
                                .child("有爱论坛 ↗")
                                .on_click(|_, _, cx| cx.open_url(FORUM_URL)),
                        )
                        .child(caption(format!("WOWDL v{APP_VERSION}")))
                        .child(
                            div()
                                .id("check-update")
                                .text_xs()
                                .text_color(rgb(if checking_update { 0x64748b } else { 0x73b8f2 }))
                                .when(!checking_update, |element| element.cursor_pointer())
                                .child(if checking_update {
                                    "检查中…"
                                } else {
                                    "检查更新"
                                })
                                .on_click(cx.listener(|view, _, _, cx| view.check_update(cx))),
                        )
                        .child(
                            div()
                                .id("update-status")
                                .text_xs()
                                .text_color(rgb(if update_available { 0x73b8f2 } else { 0x91a2bb }))
                                .when(update_available, |element| element.cursor_pointer())
                                .child(update_status)
                                .on_click(move |_, _, cx| {
                                    if update_available {
                                        cx.open_url(RELEASES_URL);
                                    }
                                }),
                        ),
                );

            let hero = div()
                .flex_none()
                .w_full()
                .h(px(182.))
                .p_6()
                .rounded_lg()
                .overflow_hidden()
                .bg(gpui::linear_gradient(
                    112.,
                    gpui::linear_color_stop(rgb(0x102b45), 0.),
                    gpui::linear_color_stop(rgb(0x1e2434), 1.),
                ))
                .border_1()
                .border_color(rgb(0x2a475f))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(accent))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child("WORLD OF WARCRAFT"),
                        )
                        .child(
                            div()
                                .text_3xl()
                                .font_weight(gpui::FontWeight::BOLD)
                                .child(format!("魔兽世界 · {edition}")),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(0xb4c8df))
                                .child("选择具体客户端版本，下载至本地目录。"),
                        )
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .px_3()
                                        .py_1()
                                        .rounded_md()
                                        .bg(rgb(0x29445d))
                                        .text_xs()
                                        .child(editions[self.product]),
                                )
                                .child(caption(format!("当前官方版本  {}", self.current_version))),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .size(px(112.))
                        .rounded_lg()
                        .border_1()
                        .border_color(rgb(0x46627e))
                        .bg(rgb(0x182b40))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(52.))
                        .text_color(rgb(accent))
                        .font_weight(gpui::FontWeight::BOLD)
                        .child("W"),
                );

            let version_panel = panel()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(section("游戏版本"))
                        .child(
                            button(
                                "reload-versions".into(),
                                if self.loading_versions {
                                    "查询中…"
                                } else {
                                    "刷新"
                                },
                                false,
                                enabled,
                            )
                            .on_click(cx.listener(|view, _, _, cx| view.load_versions(cx, true))),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(0x9cafc9))
                        .child(self.version_status.clone()),
                )
                .child(
                    div()
                        .id("live-version")
                        .flex()
                        .items_center()
                        .justify_between()
                        .p_3()
                        .rounded_md()
                        .bg(rgb(if self.selected_build.is_none() {
                            0x203c5b
                        } else {
                            0x19283b
                        }))
                        .border_1()
                        .border_color(rgb(if self.selected_build.is_none() {
                            0x4a9ef0
                        } else {
                            0x30435c
                        }))
                        .when(enabled, |element| {
                            element
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(0x294866)))
                        })
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child("官方当前版本"),
                                )
                                .child(caption(self.current_version.clone())),
                        )
                        .child(div().text_sm().text_color(rgb(0x78bdff)).child(
                            if self.selected_build.is_none() {
                                "已选择"
                            } else {
                                "选择"
                            },
                        ))
                        .on_click(cx.listener(|view, _, _, cx| {
                            if !snapshot(&view.progress).running && !view.loading_versions {
                                view.selected_build = None;
                                view.reset_routes();
                                cx.notify();
                            }
                        })),
                )
                .when(!builds.is_empty(), |element| {
                    element
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .pt_2()
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child("历史客户端"),
                                )
                                .child(caption(format!("{} 个 Build", builds.len()))),
                        )
                        .child(caption("按版本系列筛选"))
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_1()
                                .child(
                                    button(
                                        "all-series".into(),
                                        "全部",
                                        self.series.is_none(),
                                        enabled,
                                    )
                                    .on_click(cx.listener(
                                        |view, _, _, cx| {
                                            if !snapshot(&view.progress).running
                                                && !view.loading_versions
                                            {
                                                view.series = None;
                                                view.page = 0;
                                                cx.notify();
                                            }
                                        },
                                    )),
                                )
                                .children(series_list.into_iter().map(|series| {
                                    let selected = self.series.as_ref() == Some(&series);
                                    button(
                                        format!("series-{series}").into(),
                                        series.clone(),
                                        selected,
                                        enabled,
                                    )
                                    .on_click(cx.listener(
                                        move |view, _, _, cx| {
                                            if !snapshot(&view.progress).running
                                                && !view.loading_versions
                                            {
                                                view.series = Some(series.clone());
                                                view.page = 0;
                                                cx.notify();
                                            }
                                        },
                                    ))
                                })),
                        )
                        .child(caption("具体版本 / Build"))
                        .child(
                            div().flex().flex_wrap().gap_2().children(
                                filtered
                                    .iter()
                                    .skip(page * VERSION_PAGE)
                                    .take(VERSION_PAGE)
                                    .enumerate()
                                    .map(|(index, build)| {
                                        let selected =
                                            self.selected_build.as_ref().is_some_and(|selected| {
                                                selected.version == build.version
                                                    && selected.metadata == build.metadata
                                            });
                                        let build = (*build).clone();
                                        button(
                                            format!("build-{page}-{index}").into(),
                                            build.version.clone(),
                                            selected,
                                            enabled,
                                        )
                                        .on_click(
                                            cx.listener(move |view, _, _, cx| {
                                                if !snapshot(&view.progress).running
                                                    && !view.loading_versions
                                                {
                                                    view.selected_build = Some(build.clone());
                                                    view.reset_routes();
                                                    cx.notify();
                                                }
                                            }),
                                        )
                                    }),
                            ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .pt_2()
                                .child(
                                    button(
                                        "prev-version-page".into(),
                                        "上一页",
                                        false,
                                        enabled && page > 0,
                                    )
                                    .on_click(cx.listener(
                                        move |view, _, _, cx| {
                                            if !snapshot(&view.progress).running
                                                && !view.loading_versions
                                            {
                                                view.page = page.saturating_sub(1);
                                                cx.notify();
                                            }
                                        },
                                    )),
                                )
                                .child(caption(format!(
                                    "第 {} / {} 页 · {} 个版本",
                                    page + 1,
                                    pages,
                                    filtered.len()
                                )))
                                .child(
                                    button(
                                        "next-version-page".into(),
                                        "下一页",
                                        false,
                                        enabled && page + 1 < pages,
                                    )
                                    .on_click(cx.listener(
                                        move |view, _, _, cx| {
                                            if !snapshot(&view.progress).running
                                                && !view.loading_versions
                                            {
                                                view.page = (page + 1).min(pages - 1);
                                                cx.notify();
                                            }
                                        },
                                    )),
                                ),
                        )
                });

            let preferences =
                panel()
                    .w(px(230.))
                    .flex_none()
                    .child(section("下载设置"))
                    .child(caption("区服 / REGION"))
                    .child(div().flex().flex_wrap().gap_1().children(
                        REGIONS.iter().enumerate().map(|(index, (label, _))| {
                            button(
                                format!("region-{index}").into(),
                                *label,
                                self.region == index,
                                enabled,
                            )
                            .on_click(cx.listener(
                                move |view, _, _, cx| {
                                    if !snapshot(&view.progress).running
                                        && !view.loading_versions
                                        && view.region != index
                                    {
                                        view.region = index;
                                        view.reset_routes();
                                        view.load_versions(cx, false);
                                        cx.notify();
                                    }
                                },
                            ))
                        }),
                    ))
                    .child(caption("语言 / LANGUAGE"))
                    .child(div().flex().flex_wrap().gap_1().children(
                        LOCALES.iter().enumerate().map(|(index, locale)| {
                            button(
                                format!("locale-{index}").into(),
                                *locale,
                                self.locale == index,
                                enabled,
                            )
                            .on_click(cx.listener(
                                move |view, _, _, cx| {
                                    if !snapshot(&view.progress).running && !view.loading_versions {
                                        view.locale = index;
                                        cx.notify();
                                    }
                                },
                            ))
                        }),
                    ))
                    .child(div().h(px(1.)).bg(rgb(0x2c3d54)))
                    .child(div().h(px(1.)).bg(rgb(0x2c3d54)))
                    .child(caption("CDN 下载线路"))
                    .child(div().flex().flex_wrap().gap_1().children(
                        ROUTES.iter().enumerate().map(|(index, (label, route))| {
                            button(
                                format!("route-{index}").into(),
                                *label,
                                self.route == *route,
                                enabled,
                            )
                            .on_click(cx.listener(
                                move |view, _, _, cx| {
                                    if !snapshot(&view.progress).running
                                        && !snapshot(&view.line_test).running
                                    {
                                        view.route = (*route).into();
                                        cx.notify();
                                    }
                                },
                            ))
                        }),
                    ))
                    .child(caption(format!(
                        "优先：{}",
                        if self.route == "auto" {
                            "默认健康线路"
                        } else if self.route == "official" {
                            "官方 CDN"
                        } else {
                            &self.route
                        }
                    )))
                    .child(
                        button(
                            "speed-test".into(),
                            if line_test.running {
                                "测速中…"
                            } else {
                                "CDN 测速"
                            },
                            false,
                            enabled,
                        )
                        .on_click(cx.listener(|view, _, _, cx| view.measure_speed(cx))),
                    )
                    .child(caption(line_test.message.clone()))
                    .children(line_test.results.iter().enumerate().map(|(index, result)| {
                        let host = result.host.clone();
                        let available = result.speed_mib.is_some();
                        let selected = self.route == host;
                        div()
                            .id(("measured-line", index))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(if selected { 0x234768 } else { 0x19283b }))
                            .when(enabled && result.speed_mib.is_some(), |element| {
                                element.cursor_pointer()
                            })
                            .child(caption(host.clone()))
                            .child(div().text_sm().child(result.message.clone()))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                if available
                                    && !snapshot(&view.progress).running
                                    && !snapshot(&view.line_test).running
                                {
                                    view.route = host.clone();
                                    cx.notify();
                                }
                            }))
                    }))
                    .when(!line_test.running && best_host.is_some(), |element| {
                        element.child(
                            button("fastest-line".into(), "使用最快线路", true, enabled).on_click(
                                cx.listener(move |view, _, _, cx| {
                                    if !snapshot(&view.progress).running
                                        && !snapshot(&view.line_test).running
                                    {
                                        if let Some(host) = best_host.as_ref() {
                                            view.route = host.clone();
                                            cx.notify();
                                        }
                                    }
                                }),
                            ),
                        )
                    })
                    .child(caption("安装位置"))
                    .child(
                        div()
                            .min_h(px(54.))
                            .p_2()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(0x30435c))
                            .bg(rgb(0x0f1a29))
                            .text_sm()
                            .child(directory),
                    )
                    .child(
                        button("choose".into(), "更改目录", false, enabled).on_click(cx.listener(
                            |view, _, _, cx| {
                                if !view.loading_versions {
                                    view.choose_directory(cx);
                                }
                            },
                        )),
                    )
                    .child(div().h(px(1.)).bg(rgb(0x2c3d54)))
                    .child(caption("已选择版本"))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(chosen.clone()),
                    )
                    .child(caption(if self.selected_build.is_some() {
                        "历史版本使用社区存档与官方 CDN，资源可能不完整。"
                    } else {
                        "当前版本使用官方版本服务。"
                    }));

            let footer = div()
                .flex_none()
                .px_5()
                .py_4()
                .bg(rgb(0x111b2a))
                .border_t_1()
                .border_color(rgb(0x2b3b51))
                .flex()
                .items_center()
                .gap_4()
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .id("start")
                                .w(px(154.))
                                .h(px(52.))
                                .rounded_md()
                                .bg(rgb(if ready { 0x087bd0 } else { 0x304258 }))
                                .text_color(rgb(if ready { 0xffffff } else { 0x9dabc0 }))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_lg()
                                .font_weight(gpui::FontWeight::BOLD)
                                .when(ready, |element| {
                                    element
                                        .cursor_pointer()
                                        .hover(|style| style.bg(rgb(0x2598e9)))
                                })
                                .child(if state.running {
                                    "下载中"
                                } else {
                                    "安装 / 继续"
                                })
                                .on_click(cx.listener(|view, _, _, cx| view.start(cx))),
                        )
                        .when(state.running, |element| {
                            element.child(button("cancel".into(), "取消", false, true).on_click(
                                cx.listener(|view, _, _, cx| {
                                    if let Some(cancel) = &view.cancel {
                                        cancel.cancel();
                                    }
                                    update_state(&view.progress, |state| {
                                        state.message = "正在取消…".into()
                                    });
                                    cx.notify();
                                }),
                            ))
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(div().min_w_0().text_sm().child(state.message.clone()))
                                .child(caption(format!("{speed} · {percent:.1}%"))),
                        )
                        .child(
                            div().h(px(7.)).rounded_full().bg(rgb(0x293b50)).child(
                                div()
                                    .h_full()
                                    .w(relative(state.fraction()))
                                    .rounded_full()
                                    .bg(rgb(0x289aef)),
                            ),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_between()
                                .gap_2()
                                .child(caption(format!(
                                    "{:.1} / {:.1} MiB",
                                    state.bytes as f64 / mib,
                                    state.total as f64 / mib
                                )))
                                .child(caption(if state.version.is_empty() {
                                    format!("目标：{chosen}")
                                } else {
                                    state.version.clone()
                                })),
                        ),
                );

            div()
                .size_full()
                .flex()
                .flex_col()
                .bg(rgb(0x0b1420))
                .text_color(rgb(0xe9f0f9))
                .child(header)
                .child(
                    div().flex_1().min_h_0().flex().child(sidebar).child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .id("content-scroll")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .flex()
                                    .flex_col()
                                    .gap_4()
                                    .p_5()
                                    .child(hero)
                                    .child(
                                        div()
                                            .flex()
                                            .items_start()
                                            .gap_4()
                                            .child(version_panel)
                                            .child(preferences),
                                    ),
                            )
                            .child(footer),
                    ),
                )
        }
    }

    pub fn run() {
        Application::new().run(|cx: &mut App| {
            cx.on_window_closed(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let bounds = Bounds::centered(None, size(px(1100.), px(760.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(910.), px(600.))),
                    titlebar: Some(gpui::TitlebarOptions {
                        title: Some("WOWDL · 魔兽世界客户端下载器".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |_, cx| {
                    cx.new(|cx| {
                        let mut view = Downloader::default();
                        view.load_versions(cx, false);
                        view.check_update(cx);
                        view
                    })
                },
            )
            .expect("打开 wowdl 窗口");
            cx.activate(true);
        });
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn compares_published_wowdl_versions() {
            use serde_json::json;

            assert_eq!(
                release_status("0.1.0", &json!([])).unwrap(),
                UpdateStatus::NoRelease
            );
            assert_eq!(
                release_status("0.1.0", &json!([{"tag_name": "wowdl-v0.1.0"}])).unwrap(),
                UpdateStatus::Current
            );
            assert_eq!(
                release_status(
                    "0.9.0",
                    &json!([
                        {"tag_name": "wowdl-v0.10.0"},
                        {"tag_name": "v0.9.1"},
                        {"tag_name": "not-a-version"},
                        {"tag_name": "v99.0.0", "draft": true}
                    ])
                )
                .unwrap(),
                UpdateStatus::Available("0.10.0".into())
            );
            assert!(release_status("0.1.0", &json!({"message": "rate limited"})).is_err());
        }

        #[test]
        fn selected_mirror_remains_first_with_fallbacks() {
            let make = |host: &str| CdnEndpoint {
                host: host.into(),
                path: "tpr/wow".into(),
                product_path: None,
                scheme: Some("https".into()),
                is_fallback: false,
                strict: false,
                max_hosts: None,
            };
            let mut endpoints = vec![
                make("official.example"),
                make("archive.wow.tools"),
                make("casc.wago.tools"),
            ];
            order_routes(&mut endpoints, "casc.wago.tools");
            assert_eq!(endpoints[0].host, "casc.wago.tools");
            assert_eq!(endpoints.len(), 3);
            order_routes(&mut endpoints, "official");
            assert_eq!(endpoints[0].host, "official.example");
        }

        #[test]
        fn history_keeps_selected_hashes() {
            let mut build = BuildInfo {
                product: "wow_classic_era".into(),
                version: "1.13.2.31650".into(),
                build: 31650,
                version_type: "live".into(),
                region: None,
                timestamp: None,
                created_at: None,
                metadata: HashMap::from([
                    ("build_config".into(), "a".repeat(32)),
                    ("cdn_config".into(), "b".repeat(32)),
                    ("is_bgdl".into(), "false".into()),
                ]),
            };
            assert_eq!(version_series(&build.version), "1.13");
            assert!(downloadable_build(&build));
            let mut metadata = ProductMetadata {
                build_config: "c".repeat(32),
                cdn_config: "d".repeat(32),
                cdn_path: "tpr/wow".into(),
                endpoints: vec![],
                version_name: "1.15.9.71313".into(),
                build_id: "71313".into(),
                keyring_hash: Some("e".repeat(32)),
                product_config_hash: None,
                config_path: None,
            };
            use_historical_build(&mut metadata, "wow_classic_era", build.clone())
                .expect("valid selected build");
            assert_eq!(metadata.version_name, build.version);
            assert_eq!(metadata.build_config, "a".repeat(32));
            assert_eq!(metadata.cdn_config, "b".repeat(32));
            assert!(metadata.keyring_hash.is_none());
            assert!(!metadata.endpoints.is_empty());
            build.metadata.insert("is_bgdl".into(), "true".into());
            assert!(!downloadable_build(&build));
        }

        #[test]
        fn tracks_only_completed_bytes_and_clamps_progress() {
            let mut state = Progress::default();
            state.event(ProgressEvent::MetadataResolved {
                artifacts: 2,
                total_bytes: 100,
            });
            state.event(ProgressEvent::FileDownloading {
                path: "test".into(),
                size: 50,
            });
            assert_eq!(state.fraction(), 0.0);
            state.event(ProgressEvent::FileComplete {
                path: "test".into(),
                bytes: 50,
            });
            assert_eq!(state.fraction(), 0.5);
            state.event(ProgressEvent::FileComplete {
                path: "test2".into(),
                bytes: 100,
            });
            assert_eq!(state.fraction(), 1.0);
        }
    }
}

#[cfg(windows)]
fn main() {
    windows::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("wowdl currently supports Windows x64 only");
    std::process::exit(1);
}
