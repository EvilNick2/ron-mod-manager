use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::Value;
use tauri_plugin_opener::OpenerExt;

async fn execute_graphql_query(client: &reqwest::Client, api_key: &str, query: String) -> Result<Value, String> {
    let body = serde_json::json!({ "query": query });
    let res = client
        .post("https://api.nexusmods.com/v2/graphql")
        .header("apikey", api_key)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            println!("[SEARCH] Network error: {}", e);
            e.to_string()
        })?;

    println!("[SEARCH] Response status: {}", res.status());
    if res.status().is_success() {
        res.json::<Value>().await.map_err(|e| e.to_string())
    } else {
        let status = res.status();
        let body_text = res.text().await.unwrap_or_default();
        println!("[SEARCH] Error response: {} - {}", status, body_text);
        Err(format!("Nexus v2 API Error {}: {}", status, body_text))
    }
}

#[tauri::command]
pub async fn fetch_mod_metadata(game_domain: String, mod_id: u32) -> Result<Value, String> {
    let api_key = crate::config::get_api_key()?.ok_or("No API key found. Please log in first.")?;

    let url = format!("https://api.nexusmods.com/v1/games/{}/mods/{}.json", game_domain, mod_id);
    let mut headers = HeaderMap::new();
    headers.insert("apikey", HeaderValue::from_str(&api_key).unwrap());
    headers.insert("accept", HeaderValue::from_static("application/json"));

    let client = reqwest::Client::new();
    let res = client.get(&url).headers(headers).send().await.map_err(|e| e.to_string())?;

    if res.status().is_success() {
        let json = res.json::<Value>().await.map_err(|e| e.to_string())?;
        Ok(json)
    } else {
        Err(format!("Nexus API Error: {}", res.status()))
    }
}

/// One downloadable file on a mod's Nexus files tab, such as a "Low" or "ATAK" variant
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct NexusFile {
    pub file_id: u64,
    pub name: String,
    pub version: Option<String>,
    pub category: Option<String>,
    pub file_name: String,
    pub uploaded_timestamp: u64,
}

pub(crate) fn parse_mod_files(json: &Value) -> Vec<NexusFile> {
    let text = |f: &Value, key: &str| f.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    json.get("files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|f| Some(NexusFile {
            file_id: f.get("file_id")?.as_u64()?,
            name: text(f, "name")?,
            version: text(f, "version"),
            category: text(f, "category_name"),
            file_name: text(f, "file_name")?,
            uploaded_timestamp: f.get("uploaded_timestamp").and_then(Value::as_u64).unwrap_or(0),
        }))
        .collect()
}

// The upload time Nexus puts at the end of its archive names, `<title>-<mod id>-<version>-<time>.zip`,
// still there when a browser adds " (1)" or the title was changed
fn upload_time_in_name(archive_name: &str) -> Option<u64> {
    let stem = archive_name.rsplit_once('.').map_or(archive_name, |(stem, _)| stem);
    let stem = match stem.rsplit_once(" (") {
        Some((head, tail)) if tail.ends_with(')') && tail[..tail.len() - 1].chars().all(|c| c.is_ascii_digit()) => head,
        _ => stem,
    };
    let (_, time) = stem.rsplit_once('-')?;
    (time.len() >= 9 && time.chars().all(|c| c.is_ascii_digit())).then(|| time.parse().ok()).flatten()
}

/// The Nexus file an archive was downloaded as: by its exact name, else by the upload time in its name
pub(crate) fn match_file<'a>(archive_name: &str, files: &'a [NexusFile]) -> Option<&'a NexusFile> {
    files.iter().find(|f| f.file_name.eq_ignore_ascii_case(archive_name)).or_else(|| {
        let time = upload_time_in_name(archive_name)?;
        files.iter().find(|f| f.uploaded_timestamp == time)
    })
}

/// MAIN files first, then the other kinds, with old and archived files last. Newest first within each.
/// Main files first for a mod, optional files first for an addon, old files last, newest first in each
pub(crate) fn sort_for_picker(mut files: Vec<NexusFile>, for_addon: bool) -> Vec<NexusFile> {
    let rank = |f: &NexusFile| match f.category.as_deref() {
        Some("OLD_VERSION") | Some("ARCHIVED") => 2,
        Some("MAIN") => if for_addon { 1 } else { 0 },
        _ => if for_addon { 0 } else { 1 },
    };
    files.sort_by(|a, b| rank(a).cmp(&rank(b)).then(b.uploaded_timestamp.cmp(&a.uploaded_timestamp)));
    files
}

fn same_version(a: &str, b: &str) -> bool {
    let bare = |v: &str| v.trim().trim_start_matches(['v', 'V']).to_ascii_lowercase();
    !bare(a).is_empty() && bare(a) == bare(b)
}

/// The file a mod installed before files were recorded most likely came from: the only MAIN file, when it is the installed version
pub(crate) fn sole_main_file<'a>(files: &'a [NexusFile], installed_version: &str) -> Option<&'a NexusFile> {
    let mut main = files.iter().filter(|f| f.category.as_deref() == Some("MAIN"));
    let only = main.next()?;
    if main.next().is_some() {
        return None;
    }
    same_version(only.version.as_deref()?, installed_version).then_some(only)
}

/// The file an addon most likely came from: sole_main_file, when the mod has no other current file such as an optional one
pub(crate) fn only_current_file<'a>(files: &'a [NexusFile], installed_version: &str) -> Option<&'a NexusFile> {
    let main = sole_main_file(files, installed_version)?;
    let current = files.iter().filter(|f| !matches!(f.category.as_deref(), Some("OLD_VERSION") | Some("ARCHIVED"))).count();
    (current == 1).then_some(main)
}

#[tauri::command]
pub async fn list_mod_files(mod_id: u32, for_addon: Option<bool>) -> Result<Vec<NexusFile>, String> {
    Ok(sort_for_picker(fetch_mod_files("readyornot", mod_id).await?, for_addon.unwrap_or(false)))
}

pub async fn fetch_mod_files(game_domain: &str, mod_id: u32) -> Result<Vec<NexusFile>, String> {
    let api_key = crate::config::get_api_key()?.ok_or("No API key found. Please log in first.")?;
    let url = format!("https://api.nexusmods.com/v1/games/{}/mods/{}/files.json", game_domain, mod_id);
    let mut headers = HeaderMap::new();
    headers.insert("apikey", HeaderValue::from_str(&api_key).map_err(|e| e.to_string())?);
    headers.insert("accept", HeaderValue::from_static("application/json"));
    let res = reqwest::Client::new().get(&url).headers(headers).send().await.map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("Nexus API Error: {}", res.status()));
    }
    let json = res.json::<Value>().await.map_err(|e| e.to_string())?;
    Ok(parse_mod_files(&json))
}

pub fn fetch_mod_changelogs_blocking(game_domain: &str, mod_id: u32) -> Result<Value, String> {
    let api_key = crate::config::get_api_key()?.ok_or("No API key found. Please log in first.")?;
    let url = format!("https://api.nexusmods.com/v1/games/{}/mods/{}/changelogs.json", game_domain, mod_id);
    let mut headers = HeaderMap::new();
    headers.insert("apikey", HeaderValue::from_str(&api_key).map_err(|e| e.to_string())?);
    headers.insert("accept", HeaderValue::from_static("application/json"));

    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let res = client.get(&url).headers(headers).send().map_err(|e| e.to_string())?;
    if res.status().is_success() {
        res.json::<Value>().map_err(|e| e.to_string())
    } else {
        Err(format!("Nexus API Error: {}", res.status()))
    }
}

// Only web pages go to the browser, never file: or other schemes the system could hand to an app
fn browser_url(url: &str) -> Result<reqwest::Url, String> {
    let parsed = reqwest::Url::parse(url.trim()).map_err(|_| format!("Not a web link: {}", url))?;
    match parsed.scheme() {
        "http" | "https" => Ok(parsed),
        _ => Err(format!("Not a web link: {}", url)),
    }
}

#[tauri::command]
pub fn open_browser_url(app_handle: tauri::AppHandle, url: String) -> Result<(), String> {
    let url = browser_url(&url)?;
    app_handle.opener().open_url(url.as_str(), None::<&str>)
        .map_err(|e| format!("Failed to open browser: {}", e))
}

#[tauri::command]
pub fn open_game_path(app_handle: tauri::AppHandle) -> Result<(), String> {
    let paks_dir = crate::vfs::get_paks_dir(&app_handle).map_err(|_| "Game path is not set yet.".to_string())?;
    std::fs::create_dir_all(&paks_dir).map_err(|e| format!("Failed to create {}: {}", paks_dir.display(), e))?;
    app_handle.opener().open_path(paks_dir.to_string_lossy().to_string(), None::<&str>)
        .map_err(|e| format!("Failed to open folder: {}", e))
}

#[tauri::command]
pub fn launch_game(app_handle: tauri::AppHandle) -> Result<(), String> {
    let config = crate::config::load_config(app_handle.clone()).map_err(|e| e.to_string())?;
    let app_id = config.game_app_id.unwrap_or(1144200);
    
    let launch_url = if let Some(opts) = config.launch_options {
        if opts.trim().is_empty() {
            format!("steam://run/{}", app_id)
        } else {
            format!("steam://run/{}//{}", app_id, opts.trim())
        }
    } else {
        format!("steam://run/{}", app_id)
    };
    
    println!("[LAUNCH] Initiating game start for AppID: {} with URL: {}", app_id, launch_url);
    
    app_handle.opener().open_url(launch_url, None::<&str>)
        .map_err(|e| format!("Failed to launch game: {}", e))?;
    crate::usage::report_launch(&app_handle);
    Ok(())
}

#[tauri::command]
pub async fn fetch_trending_mods(game_domain: String) -> Result<Value, String> {
    let api_key = crate::config::get_api_key()?.ok_or("No API key found. Please log in first.")?;

    let url = format!("https://api.nexusmods.com/v1/games/{}/mods/trending.json", game_domain);
    let mut headers = HeaderMap::new();
    headers.insert("apikey", HeaderValue::from_str(&api_key).unwrap());
    headers.insert("accept", HeaderValue::from_static("application/json"));

    let client = reqwest::Client::new();
    let res = client.get(&url).headers(headers).send().await.map_err(|e| e.to_string())?;

    if res.status().is_success() {
        let json = res.json::<Value>().await.map_err(|e| e.to_string())?;
        Ok(json)
    } else {
        Err(format!("Nexus API Error: {}", res.status()))
    }
}

#[tauri::command]
pub async fn fetch_latest_mods(game_domain: String) -> Result<Value, String> {
    let api_key = crate::config::get_api_key()?.ok_or("No API key found. Please log in first.")?;
    let url = format!("https://api.nexusmods.com/v1/games/{}/mods/latest_updated.json?period=1m", game_domain);
    let mut headers = HeaderMap::new();
    headers.insert("apikey", HeaderValue::from_str(&api_key).unwrap());
    headers.insert("accept", HeaderValue::from_static("application/json"));

    let client = reqwest::Client::new();
    let res = client.get(&url).headers(headers).send().await.map_err(|e| e.to_string())?;
    
    if res.status().is_success() {
        Ok(res.json::<Value>().await.map_err(|e| e.to_string())?)
    } else {
        Err(format!("Nexus API Error: {}", res.status()))
    }
}

#[tauri::command]
pub async fn search_nexus_mods(app_handle: tauri::AppHandle, offset: u32, search_query: Option<String>) -> Result<Value, String> {
    let api_key = crate::config::get_api_key()?.ok_or("No API key found. Please log in first.")?;
    let config = crate::config::load_config(app_handle.clone()).map_err(|e| e.to_string())?;
    let game_domain = config.game_domain.unwrap_or_else(|| "readyornot".to_string());

    let client = reqwest::Client::new();
    let normalized_query = search_query.unwrap_or_default().trim().to_string();
    let escaped_query = normalized_query
        .replace('\\', "\\\\")
        .replace('\"', "\\\"");
    let base_filter_clause = format!(r#"gameDomainName: [{{ op: EQUALS, value: "{}" }}]"#, game_domain);
    let has_search = !escaped_query.is_empty();
    let filter_clause = if !has_search {
        base_filter_clause.clone()
    } else {
        format!(
            r#"gameDomainName: [{{ op: EQUALS, value: "{}" }}], name: [{{ op: WILDCARD, value: "{}" }}]"#,
            game_domain,
            escaped_query
        )
    };

    let query = format!(
        r#"{{ mods(filter: {{ {} }}, sort: [{{ downloads: {{ direction: DESC }} }}], count: 20, offset: {}) {{ nodes {{ uid modId name summary pictureUrl version author createdAt updatedAt downloads endorsements }} totalCount }} }}"#,
        filter_clause,
        offset
    );

    println!(
        "[SEARCH] offset={}, raw_search_query='{}', escaped_search_query='{}'",
        offset, normalized_query, escaped_query
    );
    println!("[SEARCH] GraphQL query body: {}", query);
    let mut json = execute_graphql_query(&client, &api_key, query).await?;
    println!("[SEARCH] Response keys: {:?}", json.as_object().map(|o| o.keys().collect::<Vec<_>>()));
    if let Some(errors) = json.get("errors") {
        println!("[SEARCH] GraphQL errors: {}", errors);
    }
    let node_count = json
        .get("data")
        .and_then(|d| d.get("mods"))
        .and_then(|m| m.get("nodes"))
        .and_then(|n| n.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    println!("[SEARCH] Got {} mod nodes", node_count);

    if has_search && node_count == 0 {
        let stemmed_query = format!(
            r#"{{ mods(filter: {{ gameDomainName: [{{ op: EQUALS, value: "{}" }}], nameStemmed: [{{ op: EQUALS, value: "{}" }}] }}, sort: [{{ downloads: {{ direction: DESC }} }}], count: 20, offset: {}) {{ nodes {{ uid modId name summary pictureUrl version author createdAt updatedAt downloads endorsements }} totalCount }} }}"#,
            game_domain,
            escaped_query,
            offset
        );
        println!(
            "[SEARCH] Name wildcard returned 0 nodes. Retrying with nameStemmed query: {}",
            stemmed_query
        );
        json = execute_graphql_query(&client, &api_key, stemmed_query).await?;
    }

    let retry_node_count = json
        .get("data")
        .and_then(|d| d.get("mods"))
        .and_then(|m| m.get("nodes"))
        .and_then(|n| n.as_array())
        .map(|a| a.len())
        .unwrap_or(0);

    if has_search && retry_node_count == 0 {
        println!("[SEARCH] Query returned 0 nodes with server-side filters. Falling back to paged browse + local contains filtering.");
        let lowered_query = normalized_query.to_lowercase();
        let mut matched_nodes: Vec<Value> = Vec::new();

        for page in 0..30u32 {
            let page_offset = page * 100;
            let fallback_query = format!(
                r#"{{ mods(filter: {{ {} }}, sort: [{{ updatedAt: {{ direction: DESC }} }}], count: 100, offset: {}) {{ nodes {{ uid modId name summary pictureUrl version author createdAt updatedAt downloads endorsements }} totalCount }} }}"#,
                base_filter_clause, page_offset
            );

            println!("[SEARCH] Fallback page query offset={}", page_offset);
            let page_json = execute_graphql_query(&client, &api_key, fallback_query).await?;
            let page_nodes = page_json
                .get("data")
                .and_then(|d| d.get("mods"))
                .and_then(|m| m.get("nodes"))
                .and_then(|n| n.as_array())
                .cloned()
                .unwrap_or_default();

            if page_nodes.is_empty() {
                break;
            }

            for node in page_nodes {
                let name = node.get("name").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                let summary = node.get("summary").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                if name.contains(&lowered_query) || summary.contains(&lowered_query) {
                    matched_nodes.push(node);
                }
            }

            if matched_nodes.len() >= 40 {
                break;
            }
        }

        json = serde_json::json!({
            "data": {
                "mods": {
                    "nodes": matched_nodes,
                    "totalCount": matched_nodes.len()
                }
            }
        });
        println!("[SEARCH] Local fallback matched {} nodes", json["data"]["mods"]["totalCount"]);
    }

    if json.get("data").is_none() {
        println!("[SEARCH] No 'data' field in response. Full response: {}", json);
    }
    Ok(json)
}

#[tauri::command]
pub async fn download_online_mod(app_handle: tauri::AppHandle, game_domain: String, mod_id: u32) -> Result<(), String> {
    let api_key = crate::config::get_api_key()?.ok_or("No API key found. Please log in first.")?;
    let client = reqwest::Client::new();
    let mut headers = HeaderMap::new();
    headers.insert("apikey", HeaderValue::from_str(&api_key).unwrap());
    headers.insert("accept", HeaderValue::from_static("application/json"));

    let files_url = format!("https://api.nexusmods.com/v1/games/{}/mods/{}/files.json", game_domain, mod_id);
    let files_res = client.get(&files_url).headers(headers.clone()).send().await.map_err(|e| e.to_string())?;
    if !files_res.status().is_success() {
        return Err(format!("Failed to retrieve mod files: {}", files_res.status()));
    }
    let files_json = files_res.json::<Value>().await.map_err(|e| e.to_string())?;
    let files_array = files_json["files"].as_array().ok_or("Invalid files payload")?;
    if files_array.is_empty() {
        return Err("This mod has no files available to download.".to_string());
    }

    let mut target_file = &files_array[0];
    for f in files_array {
        if f["is_primary"].as_bool().unwrap_or(false) {
            target_file = f;
            break;
        }
    }

    let file_id = target_file["file_id"][0].as_u64().unwrap_or_else(|| target_file["file_id"].as_u64().unwrap_or(0));
    if file_id == 0 {
        return Err("Could not determine primary file ID.".to_string());
    }

    let link_url = format!("https://api.nexusmods.com/v1/games/{}/mods/{}/files/{}/download_link.json", game_domain, mod_id, file_id);
    let link_res = client.get(&link_url).headers(headers).send().await.map_err(|e| e.to_string())?;
    if !link_res.status().is_success() {
        return Err(format!("Failed to negotiate download link: {}", link_res.status()));
    }
    let link_json = link_res.json::<Value>().await.map_err(|e| e.to_string())?;
    let links_array = link_json.as_array().ok_or("Missing download links payload")?;
    if links_array.is_empty() { return Err("No download mirrors available.".to_string()); }
    let download_uri = links_array[0]["URI"].as_str().ok_or("URI missing in mirror JSON")?;

    let storage_dir = match crate::config::load_config(app_handle.clone())?.mod_storage_path {
        Some(p) => std::path::PathBuf::from(p),
        None => std::path::PathBuf::from(crate::config::get_default_storage_path(app_handle.clone())),
    };
    let temp_zip = storage_dir.join(format!("downloaded_{}.zip", mod_id));
    let mut download_req = client.get(download_uri).send().await.map_err(|e| e.to_string())?;
    if !download_req.status().is_success() {
        return Err("Failed to stream raw file bytes".to_string());
    }

    let mut file = std::fs::File::create(&temp_zip).map_err(|e| e.to_string())?;
    while let Some(chunk) = download_req.chunk().await.map_err(|e| e.to_string())? {
        use std::io::Write;
        file.write_all(&chunk).map_err(|e| e.to_string())?;
    }

    crate::vfs::install_mod_archive(app_handle.clone(), temp_zip.to_string_lossy().to_string(), mod_id.to_string(), Some(file_id)).await?;
    std::fs::remove_file(temp_zip).ok();

    Ok(())
}

#[cfg(test)]
mod browser_url_tests {
    use super::browser_url;

    #[test]
    fn only_web_links_open() {
        assert!(browser_url("https://www.nexusmods.com/readyornot/mods/1").is_ok());
        assert!(browser_url("http://example.com/").is_ok());
        for bad in ["file:///etc/passwd", "javascript:alert(1)", "smb://host/share", "steam://run/1144200", "not a url", ""] {
            assert!(browser_url(bad).is_err(), "{} should be refused", bad);
        }
    }
}

#[cfg(test)]
mod nexus_file_tests {
    use super::{match_file, only_current_file, parse_mod_files, sole_main_file, NexusFile};

    fn files() -> Vec<NexusFile> {
        let json: serde_json::Value = serde_json::from_str(include_str!("../testdata/nexus_files_3063.json")).unwrap();
        parse_mod_files(&json)
    }

    #[test]
    fn parses_every_file() {
        let files = files();
        assert_eq!(files.len(), 34);
        let atak = files.iter().find(|f| f.file_name == "Better Vests Remastered ATAK-3063-8-1773755370.zip").unwrap();
        assert_eq!((atak.name.as_str(), atak.version.as_deref(), atak.category.as_deref()), ("Better Vests Remastered ATAK", Some("8"), Some("MAIN")));
        assert_eq!(atak.uploaded_timestamp, 1773755370);
    }

    #[test]
    fn matches_the_archive_name_nexus_serves() {
        let files = files();
        let f = match_file("Better Vests Remastered Standard-3063-10-1773756244.zip", &files).unwrap();
        assert_eq!((f.name.as_str(), f.version.as_deref()), ("Better Vests Remastered Standard", Some("10")));
    }

    #[test]
    fn matches_a_renamed_download_by_its_upload_time() {
        let files = files();
        let dup = match_file("Better Vests Remastered ATAK-3063-8-1773755370 (1).zip", &files).unwrap();
        assert_eq!(dup.version.as_deref(), Some("8"));
        let renamed = match_file("atak-3063-8-1773755370.7z", &files).unwrap();
        assert_eq!(renamed.name, "Better Vests Remastered ATAK");
    }

    #[test]
    fn an_addon_comes_from_the_main_file_when_nothing_else_is_current() {
        let files = [file(1, "ARCHIVED", "1.0"), file(2, "MAIN", "1"), file(3, "OLD_VERSION", "0.9")];
        assert_eq!(only_current_file(&files, "1").map(|f| f.file_id), Some(2));
        let with_optional = [file(2, "MAIN", "1"), file(3, "OPTIONAL", "1")];
        assert!(only_current_file(&with_optional, "1").is_none());
        assert!(only_current_file(&files, "0.9").is_none());
    }

    #[test]
    fn addon_picker_lists_optional_files_first() {
        let sorted = super::sort_for_picker(vec![file(1, "MAIN", "1"), file(2, "ARCHIVED", "1"), file(3, "OPTIONAL", "1")], true);
        assert_eq!(sorted.iter().map(|f| f.file_id).collect::<Vec<_>>(), [3, 1, 2]);
    }

    #[test]
    fn picker_lists_main_files_first_newest_first() {
        let sorted = super::sort_for_picker(files(), false);
        let top: Vec<_> = sorted.iter().take(2).map(|f| (f.name.as_str(), f.category.as_deref())).collect();
        assert_eq!(top, [("Better Vests Remastered Standard", Some("MAIN")), ("Better Vests Remastered ATAK", Some("MAIN"))]);
        let old_kinds = [Some("OLD_VERSION"), Some("ARCHIVED")];
        let first_old = sorted.iter().position(|f| old_kinds.contains(&f.category.as_deref())).unwrap();
        assert!(sorted[first_old..].iter().all(|f| old_kinds.contains(&f.category.as_deref())));
        let old: Vec<_> = sorted[first_old..].iter().map(|f| f.uploaded_timestamp).collect();
        assert!(old.windows(2).all(|w| w[0] >= w[1]));
    }

    fn file(id: u64, category: &str, version: &str) -> NexusFile {
        NexusFile {
            file_id: id, name: format!("File {}", id), version: Some(version.into()), category: Some(category.into()),
            file_name: format!("file-{}.zip", id), uploaded_timestamp: id,
        }
    }

    #[test]
    fn the_only_main_file_at_the_installed_version_is_picked() {
        let files = [file(1, "ARCHIVED", "3"), file(2, "MAIN", "v4"), file(3, "OPTIONAL", "4")];
        assert_eq!(sole_main_file(&files, "4").map(|f| f.file_id), Some(2));
    }

    #[test]
    fn no_file_is_picked_when_it_is_not_certain() {
        let one_main = [file(1, "ARCHIVED", "3"), file(2, "MAIN", "4")];
        assert!(sole_main_file(&one_main, "3").is_none(), "an older install");
        assert!(sole_main_file(&one_main, "").is_none(), "no installed version");
        assert!(sole_main_file(&[file(1, "OPTIONAL", "4")], "4").is_none(), "no main file");
        assert!(sole_main_file(&files(), "10").is_none(), "two main files");
    }

    #[test]
    fn an_unknown_archive_matches_nothing() {
        let files = files();
        assert!(match_file("vests.zip", &files).is_none());
        assert!(match_file("Better Vests-3063-8-1111111111.zip", &files).is_none());
    }
}
