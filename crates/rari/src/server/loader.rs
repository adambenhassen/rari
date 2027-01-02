#![expect(clippy::missing_errors_doc, clippy::too_many_lines)]
use std::{fmt, future::Future, hash::BuildHasher, path::Path, pin::Pin};

use cow_utils::CowUtils;
use rari_error::RariError;
use rustc_hash::{FxBuildHasher, FxHashSet};
use serde_json::Value;
use tokio::fs;

use crate::{
    rendering::base::RscRenderer,
    rsc::extract_dependencies,
    runtime::{JsExecutionRuntime, factory::JsRuntimeInterface},
    server::{
        config::Config,
        host::utils::component::{
            extract_component_id, has_use_client_directive, has_use_server_directive,
            is_server_action_module, wrap_server_action_module,
        },
        middleware::proxy::script_error,
    },
    utils::path::path_to_file_url,
};

const DIST_DIR: &str = "dist";
pub const SERVER_MANIFEST_PATH: &str = "dist/server/manifest.json";

/// One thing a load of the built app put on its target, which a rebuilt slot has to get too.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Entry {
    /// A component, server action or SSR module that registered.
    Part(String),
    /// A usable export of a part, or the export that supplies its component.
    Export { part: String, export: String },
    /// By content: an emptied or replaced manifest still runs.
    ClientReferenceManifest(u64),
    /// Recorded by every load from the server manifest, with an empty id when there is none.
    UseCacheBuildId(String),
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Part(part) => f.write_str(part),
            Self::Export { part, export } => write!(f, "{part}#{export}"),
            Self::ClientReferenceManifest(fingerprint) => {
                write!(f, "client reference manifest {fingerprint:016x}")
            }
            Self::UseCacheBuildId(id) => write!(f, "use-cache build id {id:?}"),
        }
    }
}

/// What a load of the built app put on its target.
pub(crate) type Loaded = FxHashSet<Entry>;

/// Where the built app is loaded.
#[derive(Clone, Copy)]
pub(crate) enum LoadTarget<'a> {
    /// Every healthy slot, at startup.
    Pool(&'a JsExecutionRuntime),
    /// One rebuilt slot, which takes no request yet.
    Slot(&'a dyn JsRuntimeInterface),
}

impl LoadTarget<'_> {
    async fn run_script(self, name: &str, code: &str) -> Result<(), RariError> {
        match self {
            Self::Pool(runtime) => runtime.broadcast_script(name, code).await,
            Self::Slot(slot) => {
                slot.execute_script(name.to_string(), code.to_string()).await.map(drop)
            }
        }
    }

    /// Runs an async registration script and returns the exports it names. Fails unless
    /// every run reports success.
    async fn register(self, name: &str, code: &str) -> Result<Vec<String>, RariError> {
        let results = match self {
            Self::Pool(runtime) => runtime.broadcast_script_results(name, code).await?,
            Self::Slot(slot) => {
                vec![slot.execute_script(name.to_string(), code.to_string()).await?]
            }
        };
        let mut exports = Vec::new();
        for result in &results {
            exports = registered_exports(result)?;
        }
        Ok(exports)
    }

    async fn add_module(self, specifier: &str, code: String) -> Result<(), RariError> {
        match self {
            Self::Pool(runtime) => runtime.add_module_to_loader(specifier, code).await,
            Self::Slot(slot) => slot.add_module_to_loader(specifier, code).await,
        }
    }

    async fn load_and_evaluate_module(self, specifier: &str) -> Result<(), RariError> {
        match self {
            Self::Pool(runtime) => runtime.load_and_evaluate_module(specifier).await,
            Self::Slot(slot) => {
                let module_id = slot.load_es_module(specifier).await?;
                slot.evaluate_module(module_id).await.map(drop)
            }
        }
    }
}

/// A script that rejects or does not settle comes back from the runtime as a value too, so only an
/// explicit success counts.
fn registered_exports(result: &Value) -> Result<Vec<String>, RariError> {
    if result.get("success").and_then(Value::as_bool) != Some(true) {
        let cause = script_error(result).unwrap_or("registration did not report success");
        return Err(RariError::js_execution(cause.to_string()));
    }
    let exports = result.get("exports").and_then(Value::as_array).into_iter().flatten();
    Ok(exports.filter_map(Value::as_str).map(String::from).collect())
}

/// The only writer of [`Loaded`].
fn record(loaded: &mut Loaded, entry: Entry) {
    loaded.insert(entry);
}

fn record_part(loaded: &mut Loaded, part: String, exports: Vec<String>) {
    for export in exports {
        record(loaded, Entry::Export { part: part.clone(), export });
    }
    record(loaded, Entry::Part(part));
}

#[non_exhaustive]
pub struct ComponentLoader;

impl ComponentLoader {
    #[expect(clippy::missing_errors_doc)]
    pub async fn load_server_manifest_file() -> Result<Option<Value>, RariError> {
        let manifest_path = Path::new(SERVER_MANIFEST_PATH);
        if !fs::try_exists(manifest_path).await.unwrap_or(false) {
            return Ok(None);
        }

        Self::read_manifest(manifest_path).await.map(Some)
    }

    /// Loads the built app. `manifest` is the server manifest, which only production loads from.
    ///
    /// A part that fails to load is logged and left out of the result.
    pub(crate) async fn load_built_app(
        target: LoadTarget<'_>,
        manifest: Option<&Value>,
    ) -> Result<Loaded, RariError> {
        let mut loaded = Loaded::default();
        if let Some(manifest) = manifest {
            Self::load_production_components(target, manifest, &mut loaded).await?;
        }
        Self::load_ssr_client_components(target, &mut loaded).await?;
        Self::load_client_reference_manifest(target, &mut loaded).await?;
        Ok(loaded)
    }

    /// Loads the built app on a rebuilt slot, and fails unless it gets all that startup loaded.
    pub(crate) async fn restore_built_app(
        slot: &dyn JsRuntimeInterface,
        startup: &Loaded,
    ) -> Result<(), RariError> {
        // Read again rather than kept: a server that never rebuilds a slot holds no manifest.
        let manifest = Self::load_server_manifest_file().await?;
        if manifest.is_none()
            && startup.iter().any(|entry| matches!(entry, Entry::UseCacheBuildId(_)))
        {
            return Err(RariError::internal(format!("resync: {SERVER_MANIFEST_PATH} is missing")));
        }
        let restored = Self::load_built_app(LoadTarget::Slot(slot), manifest.as_ref()).await?;

        let mut missing: Vec<String> =
            startup.difference(&restored).map(ToString::to_string).collect();
        if missing.is_empty() {
            return Ok(());
        }
        missing.sort_unstable();
        Err(RariError::internal(format!("resync: not restored: {}", missing.join(", "))))
    }

    async fn load_production_components(
        target: LoadTarget<'_>,
        manifest: &Value,
        loaded: &mut Loaded,
    ) -> Result<(), RariError> {
        Self::init_use_cache_build_id(target, manifest, loaded).await?;
        let components = Self::parse_manifest_components(manifest)?;

        let mut sorted_components: Vec<_> = components.iter().collect();
        sorted_components.sort_by_key(|(id, _)| i32::from(!id.starts_with("components/")));

        for (component_id, component_info) in sorted_components {
            if component_id.starts_with("proxy_") {
                continue;
            }

            let module_specifier = component_info.get("moduleSpecifier").and_then(|s| s.as_str());

            let bundle_path =
                component_info.get("bundlePath").and_then(|p| p.as_str()).ok_or_else(|| {
                    RariError::configuration(format!("Component {component_id} missing bundlePath"))
                })?;

            let component_file = Path::new(DIST_DIR).join(bundle_path);
            if !fs::try_exists(&component_file).await.unwrap_or(false) {
                tracing::error!("Component file not found: {}", component_file.display());
                continue;
            }

            let component_code = fs::read_to_string(&component_file)
                .await
                .map_err(|_e| RariError::io("Failed to read component file".to_string()))?;

            let is_server_action = component_info
                .get("isServerAction")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);

            if let Some(specifier) = module_specifier {
                if let Err(e) = target.add_module(specifier, component_code.clone()).await {
                    tracing::error!(
                        "Failed to add component {} to module loader: {}",
                        component_id,
                        e
                    );
                    continue;
                }

                if let Err(e) = target.load_and_evaluate_module(component_id).await {
                    tracing::error!(
                        "Failed to load/evaluate component {} as ESM module: {}",
                        component_id,
                        e
                    );
                    continue;
                }

                let specifier_json = serde_json::to_string(specifier).unwrap_or_else(|e| {
                    tracing::error!(
                        "Failed to serialize module specifier for {}: {}",
                        component_id,
                        e
                    );
                    "\"\"".to_string()
                });
                let component_id_json = serde_json::to_string(component_id).unwrap_or_else(|e| {
                    tracing::error!("Failed to serialize component_id {}: {}", component_id, e);
                    "\"\"".to_string()
                });

                if is_server_action {
                    let action_registration_script = format!(
                        r#"(async function() {{
                                            try {{
                                                const moduleNamespace = await import({specifier_json});
                                                if (!globalThis['~rari']) {{
                                                    globalThis['~rari'] = {{}};
                                                }}
                                                if (!globalThis['~rari'].serverManifest) {{
                                                    globalThis['~rari'].serverManifest = {{}};
                                                }}
                                                if (!globalThis['~rari'].ssrModules) {{
                                                    globalThis['~rari'].ssrModules = {{}};
                                                }}
                                                globalThis['~rari'].serverManifest[{component_id_json}] = {{
                                                    id: {component_id_json},
                                                    chunks: [],
                                                }};
                                                globalThis['~rari'].ssrModules[{component_id_json}] = moduleNamespace;
                                                const exports = [];
                                                for (const [key, value] of Object.entries(moduleNamespace)) {{
                                                    if (typeof value === 'function') {{
                                                        const fullId = {component_id_json} + '#' + key;
                                                        globalThis['~rari'].serverManifest[fullId] = {{
                                                            id: {component_id_json},
                                                            name: key,
                                                            chunks: [],
                                                        }};
                                                        globalThis['~rari'].ssrModules[fullId] = moduleNamespace;
                                                        exports.push(key);
                                                    }}
                                                }}
                                                return {{ success: true, exports }};
                                            }} catch (error) {{
                                                console.error("Failed to register server action " + {component_id_json}, error);
                                                throw error;
                                            }}
                                        }})()"#
                    );

                    match target
                        .register(
                            &format!("register_action_{}.js", component_id.cow_replace('/', "_")),
                            &action_registration_script,
                        )
                        .await
                    {
                        Ok(exports) => {
                            record_part(loaded, format!("server action {component_id}"), exports);
                        }
                        Err(e) => {
                            tracing::error!(
                                "Failed to register server action {}: {}",
                                component_id,
                                e
                            );
                        }
                    }
                }

                if !is_server_action {
                    let skip_global_binding = component_id.starts_with("lib/");
                    let registration_script = format!(
                        r"(async function() {{
                            const result = await globalThis['~rari'].componentLoader.registerComponent({specifier_json}, {component_id_json}, {skip_global_binding});
                            if (!result || result.success !== true) {{
                                throw new Error((result && result.error) || 'Component registration failed');
                            }}
                            return result;
                        }})()"
                    );

                    match target
                        .register(
                            &format!("register_{}.js", component_id.cow_replace('/', "_")),
                            &registration_script,
                        )
                        .await
                    {
                        Ok(exports) => {
                            record_part(loaded, format!("component {component_id}"), exports);
                        }
                        Err(e) => {
                            tracing::error!(
                                "Failed to register component {} to globalThis: {}",
                                component_id,
                                e
                            );
                        }
                    }
                }
            } else {
                tracing::error!("Component {} missing moduleSpecifier in manifest.", component_id);
            }
        }

        Ok(())
    }

    pub async fn load_server_actions_from_source(
        renderer: &mut RscRenderer,
    ) -> Result<(), RariError> {
        let src_dir = Path::new("src");
        if !fs::try_exists(src_dir).await.unwrap_or(false) {
            return Ok(());
        }

        Self::scan_for_server_actions(src_dir, renderer).await?;

        Ok(())
    }

    fn scan_for_server_actions<'a>(
        dir: &'a Path,
        renderer: &'a mut RscRenderer,
    ) -> Pin<Box<dyn Future<Output = Result<(), RariError>> + 'a>> {
        Box::pin(async move {
            let mut entries = fs::read_dir(dir).await.map_err(|e| {
                RariError::io(format!("Failed to read directory {}: {}", dir.display(), e))
            })?;

            while let Some(entry) = entries
                .next_entry()
                .await
                .map_err(|e| RariError::io(format!("Failed to read directory entry: {e}")))?
            {
                let path = entry.path();
                let file_type = entry
                    .file_type()
                    .await
                    .map_err(|e| RariError::io(format!("Failed to read file type: {e}")))?;

                if file_type.is_dir() {
                    Self::scan_for_server_actions(&path, renderer).await?;
                } else if path
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|s| s == "ts" || s == "tsx" || s == "js" || s == "jsx")
                    .unwrap_or(false)
                {
                    let Ok(code) = fs::read_to_string(&path).await else {
                        continue;
                    };

                    if has_use_server_directive(&code) {
                        let path_str = path.to_string_lossy();
                        let action_id = match extract_component_id(&path_str) {
                            Ok(id) => id,
                            Err(e) => {
                                tracing::error!(
                                    "Failed to derive server action id for {}: {}",
                                    path.display(),
                                    e
                                );
                                continue;
                            }
                        };

                        let dist_path =
                            Path::new(DIST_DIR).join("server").join(format!("{action_id}.js"));

                        if fs::try_exists(&dist_path).await.unwrap_or(false) {
                            match fs::read_to_string(&dist_path).await {
                                Ok(dist_code) => {
                                    let canonical_path =
                                        fs::canonicalize(&dist_path).await.unwrap_or(dist_path);
                                    let module_specifier = path_to_file_url(&canonical_path);

                                    let esm_load_result = renderer
                                        .runtime
                                        .add_module_to_loader(&module_specifier, dist_code.clone())
                                        .await;

                                    if esm_load_result.is_ok() {
                                        if let Err(e) = renderer
                                            .runtime
                                            .load_and_evaluate_module(&action_id)
                                            .await
                                        {
                                            tracing::error!(
                                                "Failed to load/evaluate server action module {}: {}",
                                                action_id,
                                                e
                                            );
                                        } else {
                                            let module_specifier_json = serde_json::to_string(&module_specifier)
                                                        .map_err(|e| {
                                                            tracing::error!("Failed to serialize module_specifier for {}: {}", action_id, e);
                                                            RariError::internal(format!("Failed to serialize module_specifier: {e}"))
                                                        })?;
                                            let action_id_json = serde_json::to_string(&action_id)
                                                .map_err(|e| {
                                                    tracing::error!(
                                                        "Failed to serialize action_id {}: {}",
                                                        action_id,
                                                        e
                                                    );
                                                    RariError::internal(format!(
                                                        "Failed to serialize action_id: {e}"
                                                    ))
                                                })?;

                                            let registration_script = format!(
                                                r#"(async function() {{
                                                            try {{
                                                                const moduleNamespace = await import({module_specifier_json});
                                                                if (!globalThis['~rari']) {{
                                                                    globalThis['~rari'] = {{}};
                                                                }}
                                                                if (!globalThis['~rari'].serverManifest) {{
                                                                    globalThis['~rari'].serverManifest = {{}};
                                                                }}
                                                                if (!globalThis['~rari'].ssrModules) {{
                                                                    globalThis['~rari'].ssrModules = {{}};
                                                                }}
                                                                globalThis['~rari'].serverManifest[{action_id_json}] = {{
                                                                    id: {action_id_json},
                                                                    chunks: [],
                                                                }};
                                                                globalThis['~rari'].ssrModules[{action_id_json}] = moduleNamespace;
                                                                for (const [key, value] of Object.entries(moduleNamespace)) {{
                                                                    if (typeof value === 'function') {{
                                                                        const fullId = {action_id_json} + '#' + key;
                                                                        globalThis['~rari'].serverManifest[fullId] = {{
                                                                            id: {action_id_json},
                                                                            name: key,
                                                                            chunks: [],
                                                                        }};
                                                                        globalThis['~rari'].ssrModules[fullId] = moduleNamespace;
                                                                    }}
                                                                }}
                                                                return {{ success: true }};
                                                            }} catch (error) {{
                                                                console.error("Failed to register server action " + {action_id_json}, error);
                                                                throw error;
                                                            }}
                                                        }})()"#
                                            );

                                            if let Err(e) = renderer
                                                .runtime
                                                .broadcast_script(
                                                    &format!(
                                                        "register_action_{}.js",
                                                        action_id.cow_replace('/', "_")
                                                    ),
                                                    &registration_script,
                                                )
                                                .await
                                            {
                                                tracing::error!(
                                                    "Failed to register server action {}: {}",
                                                    action_id,
                                                    e
                                                );
                                            }
                                        }
                                    } else {
                                        let wrapped_code =
                                            wrap_server_action_module(&dist_code, &action_id);
                                        if let Err(e) = renderer
                                            .runtime
                                            .broadcast_script(
                                                &format!(
                                                    "load_action_{}.js",
                                                    action_id.cow_replace('/', "_")
                                                ),
                                                &wrapped_code,
                                            )
                                            .await
                                        {
                                            tracing::error!(
                                                "Failed to load server action {}: {}",
                                                action_id,
                                                e
                                            );
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::error!(
                                        "Failed to read built server action {:?}: {}",
                                        dist_path,
                                        e
                                    );
                                }
                            }
                        }
                    }
                }
            }

            Ok(())
        })
    }

    pub async fn load_app_router_components(renderer: &mut RscRenderer) -> Result<(), RariError> {
        let server_dir = Path::new(DIST_DIR).join("server");
        if !fs::try_exists(&server_dir).await.unwrap_or(false) {
            return Ok(());
        }

        Self::load_server_components_recursive(&server_dir, &server_dir, renderer, true).await?;
        Self::load_server_components_recursive(&server_dir, &server_dir, renderer, false).await?;

        Ok(())
    }

    fn load_server_components_recursive<'a>(
        dir: &'a Path,
        base_dir: &'a Path,
        renderer: &'a mut RscRenderer,
        server_actions_only: bool,
    ) -> Pin<Box<dyn Future<Output = Result<(), RariError>> + 'a>> {
        Box::pin(async move {
            let mut entries = fs::read_dir(dir).await.map_err(|e| {
                RariError::io(format!("Failed to read directory {}: {}", dir.display(), e))
            })?;

            while let Some(entry) = entries
                .next_entry()
                .await
                .map_err(|e| RariError::io(format!("Failed to read directory entry: {e}")))?
            {
                let path = entry.path();
                let file_type = entry
                    .file_type()
                    .await
                    .map_err(|e| RariError::io(format!("Failed to read file type: {e}")))?;

                if file_type.is_dir() {
                    Self::load_server_components_recursive(
                        &path,
                        base_dir,
                        renderer,
                        server_actions_only,
                    )
                    .await?;
                } else if path.extension().and_then(|s| s.to_str()) == Some("js") {
                    let file_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                    if file_name.starts_with("proxy_") {
                        continue;
                    }

                    let component_code = fs::read_to_string(&path).await.map_err(|e| {
                        RariError::io(format!("Failed to read component file: {e}"))
                    })?;

                    if is_server_action_module(&component_code) {
                        if !server_actions_only {
                            continue;
                        }
                        let relative_path = path.strip_prefix(base_dir).unwrap_or(&path);
                        let relative_str = relative_path
                            .to_str()
                            .unwrap_or("unknown")
                            .cow_replace(".js", "")
                            .cow_replace('\\', "/")
                            .into_owned();

                        let canonical_path =
                            fs::canonicalize(&path).await.unwrap_or_else(|_| path.clone());
                        let module_specifier = path_to_file_url(&canonical_path);

                        let esm_load_result = renderer
                            .runtime
                            .add_module_to_loader(&module_specifier, component_code.clone())
                            .await;

                        if esm_load_result.is_ok() {
                            if let Err(e) =
                                renderer.runtime.load_and_evaluate_module(&relative_str).await
                            {
                                tracing::error!(
                                    "Failed to load/evaluate server action module {}: {}",
                                    relative_str,
                                    e
                                );
                            } else {
                                let module_specifier_json =
                                    serde_json::to_string(&module_specifier).map_err(|e| {
                                        tracing::error!(
                                            "Failed to serialize module_specifier for {}: {}",
                                            relative_str,
                                            e
                                        );
                                        RariError::internal(format!(
                                            "Failed to serialize module_specifier: {e}"
                                        ))
                                    })?;
                                let relative_str_json = serde_json::to_string(&relative_str)
                                    .map_err(|e| {
                                        tracing::error!(
                                            "Failed to serialize relative_str {}: {}",
                                            relative_str,
                                            e
                                        );
                                        RariError::internal(format!(
                                            "Failed to serialize relative_str: {e}"
                                        ))
                                    })?;

                                let registration_script = format!(
                                    r#"(async function() {{
                                                try {{
                                                    const moduleNamespace = await import({module_specifier_json});
                                                    if (!globalThis['~rari']) {{
                                                        globalThis['~rari'] = {{}};
                                                    }}
                                                    if (!globalThis['~rari'].serverManifest) {{
                                                        globalThis['~rari'].serverManifest = {{}};
                                                    }}
                                                    if (!globalThis['~rari'].ssrModules) {{
                                                        globalThis['~rari'].ssrModules = {{}};
                                                    }}
                                                    globalThis['~rari'].serverManifest[{relative_str_json}] = {{
                                                        id: {relative_str_json},
                                                        chunks: [],
                                                    }};
                                                    globalThis['~rari'].ssrModules[{relative_str_json}] = moduleNamespace;
                                                    for (const [key, value] of Object.entries(moduleNamespace)) {{
                                                        if (typeof value === 'function') {{
                                                            const fullId = {relative_str_json} + '#' + key;
                                                            globalThis['~rari'].serverManifest[fullId] = {{
                                                                id: {relative_str_json},
                                                                name: key,
                                                                chunks: [],
                                                            }};
                                                            globalThis['~rari'].ssrModules[fullId] = moduleNamespace;
                                                        }}
                                                    }}
                                                    return {{ success: true }};
                                                }} catch (error) {{
                                                    console.error("Failed to register server action " + {relative_str_json}, error);
                                                    throw error;
                                                }}
                                            }})()"#
                                );

                                if let Err(e) = renderer
                                    .runtime
                                    .broadcast_script(
                                        &format!(
                                            "register_{}.js",
                                            relative_str.cow_replace('/', "_")
                                        ),
                                        &registration_script,
                                    )
                                    .await
                                {
                                    tracing::error!(
                                        "Failed to register server functions from {}: {}",
                                        relative_str,
                                        e
                                    );
                                }
                            }
                        } else {
                            let wrapped_code =
                                wrap_server_action_module(&component_code, &relative_str);
                            if let Err(e) = renderer
                                .runtime
                                .broadcast_script(
                                    &format!("load_{}.js", relative_str.cow_replace('/', "_")),
                                    &wrapped_code,
                                )
                                .await
                            {
                                tracing::error!(
                                    "Failed to load server actions from {}: {}",
                                    relative_str,
                                    e
                                );
                            }
                        }
                        continue;
                    }

                    if server_actions_only {
                        continue;
                    }

                    let relative_path = path.strip_prefix(base_dir).unwrap_or(&path);
                    let relative_str = relative_path
                        .to_str()
                        .unwrap_or("unknown")
                        .cow_replace(".js", "")
                        .cow_replace('\\', "/")
                        .into_owned();

                    let component_id = relative_str.clone();

                    let is_client_component = has_use_client_directive(&component_code);

                    let transformed_module_code = component_code.clone();

                    let dependencies = extract_dependencies(&component_code);

                    {
                        let mut registry = renderer.component_registry.lock();
                        let _ = registry.register_component(
                            &component_id,
                            &component_code,
                            transformed_module_code.clone(),
                            dependencies.clone().into_iter().collect(),
                        );
                    }

                    let canonical_path =
                        fs::canonicalize(&path).await.unwrap_or_else(|_| path.clone());
                    let module_specifier = path_to_file_url(&canonical_path);

                    let esm_load_result = renderer
                        .runtime
                        .add_module_to_loader(&module_specifier, component_code.clone())
                        .await;

                    if esm_load_result.is_ok() {
                        if let Err(e) =
                            renderer.runtime.load_and_evaluate_module(&component_id).await
                        {
                            tracing::error!(
                                "Failed to load/evaluate ESM module {}: {}",
                                component_id,
                                e
                            );
                        } else {
                            let skip_global_binding = component_id.starts_with("lib/");
                            let module_specifier_json = serde_json::to_string(&module_specifier)
                                .map_err(|e| {
                                    tracing::error!(
                                        "Failed to serialize module_specifier for {}: {}",
                                        component_id,
                                        e
                                    );
                                    RariError::internal(format!(
                                        "Failed to serialize module_specifier: {e}"
                                    ))
                                })?;
                            let component_id_json =
                                serde_json::to_string(&component_id).map_err(|e| {
                                    tracing::error!(
                                        "Failed to serialize component_id {}: {}",
                                        component_id,
                                        e
                                    );
                                    RariError::internal(format!(
                                        "Failed to serialize component_id: {e}"
                                    ))
                                })?;
                            let registration_script = format!(
                                r"(async function() {{
                                    const result = await globalThis['~rari'].componentLoader.registerComponent({module_specifier_json}, {component_id_json}, {skip_global_binding});
                                    if (!result || result.success !== true) {{
                                        throw new Error((result && result.error) || 'Component registration failed');
                                    }}
                                    return result;
                                }})()"
                            );

                            match renderer
                                .runtime
                                .broadcast_script(
                                    &format!("register_{}.js", component_id.cow_replace('/', "_")),
                                    &registration_script,
                                )
                                .await
                            {
                                Ok(()) => {
                                    if is_client_component {
                                        let component_id_json = serde_json::to_string(
                                            &component_id,
                                        )
                                        .unwrap_or_else(|e| {
                                            tracing::error!(
                                                "Failed to serialize component_id {}: {}",
                                                component_id,
                                                e
                                            );
                                            "\"\"".to_string()
                                        });
                                        let mark_client_script = if skip_global_binding {
                                            format!(
                                                r"(function() {{
                                                            const module = globalThis['~rsc']?.modules?.[{component_id_json}];
                                                            if (module) {{
                                                                const comp = module.default || Object.values(module).find(v => typeof v === 'function');
                                                                if (comp && typeof comp === 'function') {{
                                                                    comp['~isClientComponent'] = true;
                                                                    comp['~clientComponentId'] = {component_id_json};
                                                                }}
                                                            }}
                                                            return {{ componentId: {component_id_json}, isClient: true }};
                                                        }})()"
                                            )
                                        } else {
                                            format!(
                                                r"(function() {{
                                                            const comp = globalThis[{component_id_json}];
                                                            if (comp && typeof comp === 'function') {{
                                                                comp['~isClientComponent'] = true;
                                                                comp['~clientComponentId'] = {component_id_json};
                                                            }}
                                                            return {{ componentId: {component_id_json}, isClient: true }};
                                                        }})()"
                                            )
                                        };

                                        if let Err(e) = renderer
                                            .runtime
                                            .broadcast_script(
                                                &format!(
                                                    "mark_client_{}.js",
                                                    component_id.cow_replace('/', "_")
                                                ),
                                                &mark_client_script,
                                            )
                                            .await
                                        {
                                            tracing::error!(
                                                "Failed to mark component {} as client: {}",
                                                component_id,
                                                e
                                            );
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::error!(
                                        "Failed to register component {}: {}",
                                        component_id,
                                        e
                                    );
                                }
                            }
                        }
                    } else {
                        match renderer
                            .runtime
                            .broadcast_script(
                                &format!("load_{}.js", component_id.cow_replace('/', "_")),
                                &transformed_module_code,
                            )
                            .await
                        {
                            Ok(()) => {
                                if is_client_component {
                                    let skip_global_binding = component_id.starts_with("lib/");
                                    let component_id_json = serde_json::to_string(&component_id)
                                        .unwrap_or_else(|e| {
                                            tracing::error!(
                                                "Failed to serialize component_id {}: {}",
                                                component_id,
                                                e
                                            );
                                            "\"\"".to_string()
                                        });

                                    let mark_client_script = if skip_global_binding {
                                        format!(
                                            r"(function() {{
                                                const module = globalThis['~rsc']?.modules?.[{component_id_json}];
                                                if (module) {{
                                                    const comp = module.default || Object.values(module).find(v => typeof v === 'function');
                                                    if (comp && typeof comp === 'function') {{
                                                        comp['~isClientComponent'] = true;
                                                        comp['~clientComponentId'] = {component_id_json};
                                                    }}
                                                }}
                                                return {{ componentId: {component_id_json}, isClient: true }};
                                            }})()"
                                        )
                                    } else {
                                        format!(
                                            r"(function() {{
                                                const comp = globalThis[{component_id_json}];
                                                if (comp && typeof comp === 'function') {{
                                                    comp['~isClientComponent'] = true;
                                                    comp['~clientComponentId'] = {component_id_json};
                                                }}
                                                return {{ componentId: {component_id_json}, isClient: true }};
                                            }})()"
                                        )
                                    };

                                    if let Err(e) = renderer
                                        .runtime
                                        .broadcast_script(
                                            &format!(
                                                "mark_client_{}.js",
                                                component_id.cow_replace('/', "_")
                                            ),
                                            &mark_client_script,
                                        )
                                        .await
                                    {
                                        tracing::error!(
                                            "Failed to mark component {} as client: {}",
                                            component_id,
                                            e
                                        );
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::error!(
                                    "Failed to execute component {}: {}",
                                    component_id,
                                    e
                                );
                            }
                        }
                    }
                }
            }

            Ok(())
        })
    }

    async fn read_manifest(manifest_path: &Path) -> Result<serde_json::Value, RariError> {
        let manifest_content = fs::read_to_string(manifest_path)
            .await
            .map_err(|e| RariError::io(format!("Failed to read server manifest: {e}")))?;

        serde_json::from_str(&manifest_content)
            .map_err(|e| RariError::configuration(format!("Failed to parse server manifest: {e}")))
    }

    fn parse_manifest_components(
        manifest: &serde_json::Value,
    ) -> Result<&serde_json::Map<String, serde_json::Value>, RariError> {
        manifest.get("components").and_then(|c| c.as_object()).ok_or_else(|| {
            RariError::configuration("Invalid manifest: missing components".to_string())
        })
    }

    pub async fn load_component_from_manifest(
        component_id: &str,
        component_info: &serde_json::Value,
        renderer: &mut RscRenderer,
    ) -> Result<(), RariError> {
        let bundle_path =
            component_info.get("bundlePath").and_then(|p| p.as_str()).ok_or_else(|| {
                RariError::configuration(format!("Component {component_id} missing bundlePath"))
            })?;

        let component_file = Path::new(DIST_DIR).join(bundle_path);

        if !fs::try_exists(&component_file).await.unwrap_or(false) {
            return Err(RariError::not_found(format!(
                "Component file not found: {}",
                component_file.display()
            )));
        }

        let component_code = fs::read_to_string(&component_file)
            .await
            .map_err(|e| RariError::io(format!("Failed to read component file: {e}")))?;

        renderer
            .register_component(component_id, &component_code)
            .await
            .map_err(|e| RariError::internal(format!("Failed to register component: {e}")))
    }

    async fn load_ssr_client_components(
        target: LoadTarget<'_>,
        loaded: &mut Loaded,
    ) -> Result<(), RariError> {
        let manifest_path = Path::new(DIST_DIR).join("ssr").join("manifest.json");
        if !fs::try_exists(&manifest_path).await.unwrap_or(false) {
            return Ok(());
        }

        let init_script = r"
            if (!globalThis['~rari']) {
                globalThis['~rari'] = {};
            }
            if (!globalThis['~rari'].ssrModules) {
                globalThis['~rari'].ssrModules = {};
            }
        ";
        target
            .run_script("init_ssr_modules", init_script)
            .await
            .map_err(|e| RariError::internal(format!("Failed to initialize ssrModules: {e}")))?;

        let manifest_content = fs::read_to_string(&manifest_path)
            .await
            .map_err(|e| RariError::io(format!("Failed to read SSR manifest: {e}")))?;

        let manifest: serde_json::Value = serde_json::from_str(&manifest_content)
            .map_err(|e| RariError::internal(format!("Failed to parse SSR manifest: {e}")))?;

        let Some(entries) = manifest.as_object() else {
            return Ok(());
        };

        let mut to_import: Vec<(String, String)> = Vec::new();
        for (module_path, info) in entries {
            let bundle_path = info.get("bundlePath").and_then(|v| v.as_str()).unwrap_or_default();

            let component_file = Path::new(DIST_DIR).join(bundle_path);
            if !fs::try_exists(&component_file).await.unwrap_or(false) {
                continue;
            }

            let Ok(code) = fs::read_to_string(&component_file).await else {
                continue;
            };

            let canonical_path =
                fs::canonicalize(&component_file).await.unwrap_or_else(|_| component_file.clone());
            let module_specifier = path_to_file_url(&canonical_path);
            if let Err(e) = target.add_module(&module_specifier, code).await {
                tracing::error!("Failed to add SSR module {}: {}", module_path, e);
                continue;
            }

            to_import.push((module_path.clone(), module_specifier));
        }

        for (module_path, module_specifier) in &to_import {
            let module_path = module_path.as_str();
            let module_path_json = serde_json::to_string(module_path).unwrap_or_default();

            let exports = entries
                .get(module_path)
                .and_then(|v| v.get("exports"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter().filter_map(|v| v.as_str()).map(String::from).collect::<Vec<_>>()
                })
                .unwrap_or_default();

            let register_script = format!(
                r"(async function() {{
                    try {{
                        const mod = await import({specifier});
                        if (!globalThis['~rari'] || !globalThis['~rari'].ssrModules) {{
                            console.error('[rari] SSR: globalThis[~rari].ssrModules not initialized');
                            throw new Error('globalThis[~rari].ssrModules not initialized');
                        }}
                        globalThis['~rari'].ssrModules[{path}] = mod;

                        const exports = {exports_json};
                        for (const exportName of exports) {{
                            const fullId = {path} + '#' + exportName;
                            globalThis['~rari'].ssrModules[fullId] = mod;
                        }}

                        const usable = globalThis['~rari'].componentLoader.usableExports(mod);
                        return {{ success: true, exports: usable }};
                    }} catch (e) {{
                        console.error('[rari] SSR: Failed to import module ' + {path} + ':', e?.message || e);
                        throw e instanceof Error ? e : new Error(String(e?.message || e));
                    }}
                }})()",
                specifier = serde_json::to_string(&module_specifier).unwrap_or_default(),
                path = module_path_json,
                exports_json = serde_json::to_string(&exports).unwrap_or_else(|_| "[]".to_string()),
            );

            match target
                .register(
                    &format!("ssr_load_{}.js", module_path.cow_replace('/', "_")),
                    &register_script,
                )
                .await
            {
                Ok(exports) => record_part(loaded, format!("SSR module {module_path}"), exports),
                Err(e) => tracing::error!("Failed to load SSR module {}: {}", module_path, e),
            }
        }

        Ok(())
    }

    async fn load_client_reference_manifest(
        target: LoadTarget<'_>,
        loaded: &mut Loaded,
    ) -> Result<(), RariError> {
        let manifest_path =
            Path::new(DIST_DIR).join("server").join("client-reference-manifest.json");
        if !fs::try_exists(&manifest_path).await.unwrap_or(false) {
            return Ok(());
        }

        let manifest_content = fs::read_to_string(&manifest_path)
            .await
            .map_err(|e| RariError::io(format!("Failed to read client reference manifest: {e}")))?;

        let init_script = format!(
            r"(function() {{
                if (!globalThis['~rari']) {{
                    globalThis['~rari'] = {{}};
                }}
                globalThis['~rari'].clientReferenceManifest = {manifest_content};
            }})()"
        );

        target.run_script("init_client_reference_manifest", &init_script).await.map_err(|e| {
            RariError::internal(format!("Failed to initialize client reference manifest: {e}"))
        })?;
        let fingerprint = FxBuildHasher.hash_one(&manifest_content);
        record(loaded, Entry::ClientReferenceManifest(fingerprint));

        Ok(())
    }

    async fn init_use_cache_build_id(
        target: LoadTarget<'_>,
        manifest: &Value,
        loaded: &mut Loaded,
    ) -> Result<(), RariError> {
        let build_id = manifest
            .get("useCacheBuildId")
            .and_then(|value| value.as_str())
            .or_else(|| Config::get().and_then(|config| config.use_cache.build_id.as_deref()));

        if let Some(build_id) = build_id {
            let build_id_json =
                serde_json::to_string(build_id).unwrap_or_else(|_| "\"development\"".to_string());

            let init_script = format!(
                r"(function() {{
                    if (!globalThis['~rari']) {{
                        globalThis['~rari'] = {{}};
                    }}
                    globalThis['~rari'].useCacheBuildId = {build_id_json};
                }})()"
            );

            target.run_script("init_use_cache_build_id", &init_script).await.map_err(|e| {
                RariError::internal(format!("Failed to initialize use cache build id: {e}"))
            })?;
        }
        // Named even when there is none: another id on a rebuilt slot changes the cache keys.
        record(loaded, Entry::UseCacheBuildId(build_id.unwrap_or_default().to_string()));

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn registration_counts_only_an_explicit_success() {
        for (result, cause) in [
            (json!({ "~promiseError": true, "error": "Error: boom" }), "Error: boom"),
            (json!({ "~timeoutError": "Promise did not resolve in time" }), "did not resolve"),
            (json!({ "success": false }), "did not report success"),
            (json!(null), "did not report success"),
        ] {
            let outcome = registered_exports(&result);
            assert!(outcome.is_err_and(|error| error.to_string().contains(cause)), "{result}");
        }
    }

    #[test]
    fn registration_names_each_export() {
        let mut loaded = Loaded::default();
        let result = json!({ "success": true, "exports": ["reset"] });
        let exports = registered_exports(&result).unwrap_or_default();
        record_part(&mut loaded, "server action todo".to_string(), exports);
        let mut names: Vec<_> = loaded.iter().map(ToString::to_string).collect();
        names.sort();
        assert_eq!(names, ["server action todo", "server action todo#reset"]);
    }
}
