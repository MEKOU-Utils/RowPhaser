use std::{collections::BTreeMap, fs, path::{Path, PathBuf}};
use reqwest;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio;
use regex::Regex;
use lazy_static::lazy_static;

// --- 構造体定義 ---

#[derive(Serialize, Deserialize, Clone)]
struct IndexItem {
    id: String,
    title: String,
    category: String,
    time: String,
}

#[derive(Serialize, Deserialize)]
struct SiteIndex {
    latest_update_time: String,
    file_count: usize,
    list: Vec<IndexItem>,
}

// 追加: マスターインデックス用の構造体
#[derive(Serialize, Deserialize)]
struct CategoryMeta {
    name: String,
    path: String,          // 各サイトの index.json への相対パス
    last_modified: String,
    file_count: usize,
}

#[derive(Serialize, Deserialize)]
struct MasterIndex {
    latest_update_time: String,
    total_categories: usize,
    categories: Vec<CategoryMeta>,
}

// --- 設定 ---
const TARGET_MODEL: &str = "gemini-2.0-flash";

lazy_static! {
    static ref RE_SPACE: Regex = Regex::new(r"\s+").unwrap();
    static ref RE_NOISY: Regex = Regex::new(r"[┬┴┼┤├┐└┌━┃┏┓┗┛￣―─-]").unwrap();
    static ref RE_FOOTER: Regex = Regex::new(r"案?\s*-\s*\d+\s*-").unwrap();
}

// --- 補助関数 ---

fn clean_text(text: &str) -> String {
    let cleaned = RE_NOISY.replace_all(text, "");
    let cleaned = RE_FOOTER.replace_all(&cleaned, "");
    RE_SPACE.replace_all(&cleaned, " ").trim().to_string()
}

fn get_pdf2text(pdf_path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let output = std::process::Command::new("pdftotext").arg(pdf_path).arg("-").output()?;
    if !output.status.success() {
        return Err(format!("pdftotext failed: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(clean_text(&String::from_utf8(output.stdout)?))
}

// --- API連携 (Ollama & Gemini) ---

async fn ollama_summary(raw_text: &str) -> Result<String, Box<dyn std::error::Error>> {
    let client = reqwest::Client::new();
    let res = client.post("http://localhost:11434/api/generate")
        .json(&json!({
            "model": "llama3.1",
            "prompt": format!(
                "[Instruction]
                Analyze the following Japanese legal text and output ONLY a JSON object.
                Do not include any commentary, markdown tags, or conversational text.
                If the text is empty or unreadable, set all values to \"impossible text\".

                [Schema]
                {{
                \"purpose\": \"Objective of the amendment (Japanese)\",
                \"changes\": [\"Specific point 1 (Japanese)\", \"Specific point 2 (Japanese)\"],
                \"penalties\": \"Punishments if any (Japanese)\",
                \"enforcement_date\": \"When it starts (Japanese)\"
                }}

                [Text]
                {}", 
                raw_text
            ),
            "stream": false,
            "format": "json"
        }))
        .send().await?.json::<serde_json::Value>().await?;
    Ok(res["response"].as_str().unwrap_or_default().to_string())
}

async fn gemini_summary(combined_llama_json: &str, api_key: &str) -> Result<String, Box<dyn std::error::Error>> {
    let client = reqwest::Client::new();
    let url = format!("https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}", TARGET_MODEL, api_key);
    let prompt = format!("以下は法案の事実関係の要約である。利権構造、不透明な予算配分、権利制限などのリスクを批判的に評論せよ。回答はJSON形式のみとせよ。\n\nテキスト:\n{}", combined_llama_json);

    let body = json!({
        "contents": [{ "parts": [{ "text": prompt }] }],
        "generationConfig": { "responseMimeType": "application/json" }
    });

    let res = client.post(url).json(&body).send().await?.json::<serde_json::Value>().await?;
    if let Some(err) = res.get("error") { return Err(format!("Gemini Error: {}", err).into()); }
    let output = res["candidates"][0]["content"]["parts"][0]["text"].as_str().ok_or("Empty Gemini response")?;
    Ok(output.to_string())
}

// --- 解析 (Llama + Gemini統合) ---

async fn analyze_site(site_path: &Path, api_key: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut groups: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    
    for entry in fs::read_dir(site_path)? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) == Some("pdf") {
            let file_name = path.file_stem().unwrap().to_str().unwrap();
            let group_id: String = file_name.chars().take_while(|c| c.is_ascii_digit()).collect();
            let group_id = if group_id.is_empty() { file_name.to_string() } else { group_id };
            groups.entry(group_id).or_insert(vec![]).push(path);
        }
    }

    let total_groups = groups.len();
    for (i, (group_id, mut paths)) in groups.into_iter().enumerate() {
        let json_path = site_path.join(format!("{}.json", group_id));
        if json_path.exists() { continue; }

        println!("\n[{}/{}] Analyzing Group: {}", i + 1, total_groups, group_id);
        let mut combined_text = String::new();
        paths.sort();
        for path in paths {
            if let Ok(text) = get_pdf2text(&path) { combined_text.push_str(&text); }
        }

        let mut llama_results = Vec::new();
        let chunk_vec: Vec<String> = combined_text.chars().collect::<Vec<_>>().chunks(5000).map(|c| c.iter().collect()).collect();
        let total_chunks = chunk_vec.len();

        for (j, chunk) in chunk_vec.into_iter().enumerate() {
            // チャンク進捗を表示
            print!("\r  -> Processing Chunk {}/{}...", j + 1, total_chunks);
            use std::io::{self, Write};
            io::stdout().flush()?; 

            if let Ok(json_str) = ollama_summary(&chunk).await {
                llama_results.push(serde_json::from_str::<serde_json::Value>(&json_str).unwrap_or(json!(json_str)));
            }
        }
        println!(" [Done]");

        println!("  -> Calling Gemini for final review...");
        let gemini_analysis = gemini_summary(&serde_json::to_string(&llama_results)?, api_key).await;
        let final_output = json!({
            "group_id": group_id,
            "gemini_review": match gemini_analysis {
                Ok(ref s) => serde_json::from_str::<serde_json::Value>(s).unwrap_or(json!(s)),
                Err(ref e) => json!({ "error": e.to_string() }),
            },
            "llama_analysis": { "chunks": llama_results }
        });

        fs::write(&json_path, serde_json::to_string_pretty(&final_output)?)?;
    }

    // --- 各サイト内での index.json 作成 ---
    let mut index_list = Vec::new();
    let site_name = site_path.file_name().unwrap().to_string_lossy().to_string();
    
    for entry in fs::read_dir(site_path)? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) == Some("json") && path.file_name().unwrap() != "index.json" {
            let val: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path)?)?;
            let id = path.file_stem().unwrap().to_string_lossy().to_string();
            let title = val["gemini_review"]["title"].as_str().unwrap_or(&id).to_string();
            let modified = fs::metadata(&path)?.modified()?;
            let time_str: chrono::DateTime<chrono::Local> = modified.into();

            index_list.push(IndexItem { 
                id, 
                title, 
                category: site_name.clone(), 
                time: time_str.format("%Y-%m-%d %H:%M:%S").to_string() 
            });
        }
    }
    
    index_list.sort_by(|a, b| b.time.cmp(&a.time));
    let site_index = SiteIndex { 
        latest_update_time: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(), 
        file_count: index_list.len(), 
        list: index_list 
    };

    fs::write(site_path.join("index.json"), serde_json::to_string_pretty(&site_index)?)?;
    Ok(())
}

// --- メイン関数 ---

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenvy::dotenv().ok();
    let api_key = std::env::var("GEMINI_API_KEY").expect("GEMINI_API_KEY must be set");
    let storage_root = Path::new("../RowPhaser/storage");
    
    if !storage_root.exists() {
        return Err(format!("Storage directory not found at {}", storage_root.display()).into());
    }

    let mut categories = Vec::new();

    // 1. 各ディレクトリを解析
    for entry in fs::read_dir(storage_root)? {
        let path = entry?.path();
        if path.is_dir() {
            let site_name = path.file_name().unwrap().to_string_lossy().to_string();
            analyze_site(&path, &api_key).await?;
            
            let idx_path = path.join("index.json");
            if idx_path.exists() {
                let idx_content = fs::read_to_string(&idx_path)?;
                let idx: SiteIndex = serde_json::from_str(&idx_content)?;
                
                categories.push(CategoryMeta {
                    name: site_name.clone(),
                    path: format!("{}/index.json", site_name),
                    last_modified: idx.latest_update_time,
                    file_count: idx.file_count,
                });
            }
        }
    }

    // 2. マスターインデックス (storage/index.json) の作成
    categories.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));

    let master = MasterIndex { 
        latest_update_time: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(), 
        total_categories: categories.len(),
        categories,
    };
    
    fs::write(storage_root.join("index.json"), serde_json::to_string_pretty(&master)?)?;

    println!("Analysis completed. Master index points to {} categories.", master.total_categories);
    Ok(())
}