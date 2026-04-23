use std::{collections::HashSet, fs, path::{Path, PathBuf}};
use serde::{Deserialize, Serialize};
use sha2::{Sha256, Digest};
use regex::Regex;

#[derive(Serialize, Deserialize, Debug)]
struct TargetSite {
    site_name: String,
    base_url: String,
    crawl_pattern: String,
    max_depth: usize,
    target_files: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Config {
    targets: Vec<TargetSite>,
}

async fn download_and_diff(
    client: &reqwest::Client,
    url: &str,
    target: &TargetSite,
    prefix_id: &str, // ページIDを追加
) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    let res = client.get(url).send().await?;
    if res.status() != 200 { return Ok(None); }

    let content_type = res.headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    if !content_type.contains("application/pdf") && !url.to_lowercase().ends_with(".pdf") {
        return Ok(None);
    }

    let bytes = res.bytes().await?;
    let storage_dir = Path::new("../RowPhaser/storage").join(&target.site_name);
    fs::create_dir_all(&storage_dir)?;

    let original_filename = url.split('/').last().unwrap_or("unknown").to_string();
    
    // 修正：ファイル名の先頭にページIDを付与 (例: 213_siryou4.pdf)
    let filename = if original_filename.contains(".pdf") {
        format!("{}_{}", prefix_id, original_filename)
    } else {
        format!("{}_{}.pdf", prefix_id, original_filename)
    };
    
    let path = storage_dir.join(filename);

    let is_new = if path.exists() {
        let old_data = fs::read(&path)?;
        Sha256::digest(&bytes) != Sha256::digest(&old_data)
    } else {
        true
    };

    if is_new {
        println!("New/Updated [{}] : {}", target.site_name, path.display());
        fs::write(&path, &bytes)?;
        return Ok(Some(path));
    }
    Ok(None)
}

async fn crawl(
    client: &reqwest::Client,
    raw_url: &str,
    target: &TargetSite,
    depth: usize,
    visited: &mut HashSet<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let url = raw_url.split('#').next().unwrap_or(raw_url);
    if depth == 0 || visited.contains(url) { return Ok(()); }
    visited.insert(url.to_string());

    let res = client.get(url).send().await?;
    if res.status() != 200 { return Ok(()); }
    let html = res.text().await?;

    let prefix_id = url.split('/')
        .filter(|s| !s.is_empty())
        .last()
        .unwrap_or("index")
        .replace(".html", "");

    let a_tag_re = Regex::new(r#"(?i)<a\s+[^>]*href=["'](?P<link>[^"']+)["'][^>]*>(?P<text>(?s:.*?))</a>"#)?;

    for cap in a_tag_re.captures_iter(&html) {
        let link_str = &cap["link"];
        let link_text = &cap["text"];

        if link_str.to_lowercase().ends_with(".pdf") {
            if let Ok(full_url) = reqwest::Url::parse(url)?.join(link_str) {
                let full_url_str = full_url.as_str();

                // --- ここから修正：PDFのURLが未訪問の場合のみ処理 ---
                if !visited.contains(full_url_str) {
                    let is_match = target.target_files.iter().any(|pattern| {
                        link_str.contains(pattern) || link_text.contains(pattern)
                    });

                    if is_match {
                        // 訪問済みに登録してからダウンロード
                        visited.insert(full_url_str.to_string());
                        download_and_diff(client, full_url_str, target, &prefix_id).await?;
                    }
                }
                // --- ここまで ---
            }
        } 
        else if link_str.ends_with(".html") || link_str.contains(&target.crawl_pattern) || !link_str.contains("://") {
            if let Ok(next_url) = reqwest::Url::parse(url)?.join(link_str) {
                let next_url_str = next_url.to_string();
                if next_url.domain() == reqwest::Url::parse(&target.base_url)?.domain() {
                    Box::pin(crawl(client, &next_url_str, target, depth - 1, visited)).await?;
                }
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config_text = fs::read_to_string("url_list.json")?;
    let config: Config = serde_json::from_str(&config_text)?;
    let client = reqwest::Client::builder()
        .user_agent("MEKOU-Crawler/0.1.0")
        .build()?;

    for target in config.targets {
        println!("--- Crawling: {} ---", target.site_name);
        let mut visited = HashSet::new();
        crawl(&client, &target.base_url, &target, target.max_depth, &mut visited).await?;
    }

    Ok(())
}