use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::{Backend, CrosstermBackend},
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, Tabs},
    Frame, Terminal,
};
use std::io;

fn salak_url() -> String {
    std::env::var("SALAK_URL").unwrap_or_else(|_| "http://localhost:8000".into())
}

/// Nama tampil manusiawi dari cache katalog salak (tiket #14):
/// "Nama Produk (label: nilai)" bila keduanya ada, salah satu bila
/// hanya satu yang terisi, "-" bila SKU asing/standalone.
fn display_name(product_name: Option<&str>, variant_label: Option<&str>) -> String {
    let name = product_name.map(str::trim).filter(|s| !s.is_empty());
    let variant = variant_label.map(str::trim).filter(|s| !s.is_empty());
    match (name, variant) {
        (Some(n), Some(v)) => format!("{n} ({v})"),
        (Some(n), None) => n.to_string(),
        (None, Some(v)) => v.to_string(),
        (None, None) => "-".to_string(),
    }
}

/// Terjemahkan error API salak `{"detail": ...}` (atau badan kosong
/// dari middleware auth) menjadi pesan yang bisa ditindak staf gudang,
/// bukan JSON mentah / "HTTP 400" polos.
fn human_error(status: u16, body: &str) -> String {
    let detail = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("detail").and_then(|d| d.as_str()).map(String::from));
    if let Some(d) = detail.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return match d {
            "Insufficient stock" => {
                "Stok tidak cukup di lokasi ini untuk jumlah tersebut.".into()
            }
            "SKU not found" => {
                "SKU tidak dikenal atau belum ada stoknya — periksa eja SKU, atau cari di tab Adjustment.".into()
            }
            "Internal server error" | "movement hilang" => {
                format!("Server salak bermasalah (HTTP {status}) — coba lagi, bila tetap hubungi admin.")
            }
            "delta must not be zero" => {
                "Delta tidak boleh 0 — isi angka koreksi, mis. 5 atau -2.".into()
            }
            "quantity must be a positive integer" => {
                "Jumlah harus bilangan bulat positif.".into()
            }
            "location is required" | "warehouse_id is required" => {
                "Lokasi wajib diisi (mis. 1 atau nama lokasi gudang).".into()
            }
            "opname_id is required" => "Opname belum punya ID — muat ulang sheet lalu kirim lagi.".into(),
            _ => {
                if let Some(sku) = d.strip_prefix("unknown sku:") {
                    format!(
                        "SKU {} tidak dikenal katalog — opname hanya menerima SKU yang dikenal katalog.",
                        sku.trim()
                    )
                } else if let Some(sku) = d.strip_prefix("archived sku:") {
                    format!("SKU {} sudah diarsipkan katalog — tidak bisa di-opname.", sku.trim())
                } else if let Some(sku) = d.strip_prefix("duplicate sku in counts:") {
                    format!("SKU {} tercatat dua kali dalam satu opname.", sku.trim())
                } else if let Some(rest) = d.strip_prefix("qty_physical must not be negative:") {
                    format!("Qty fisik tidak boleh negatif ({rest}).")
                } else if let Some(rest) = d.strip_prefix("invalid sku:") {
                    format!("SKU tidak sah: {} — SKU hanya huruf kecil, angka, dan strip.", rest.trim())
                } else {
                    format!("{d} (HTTP {status})")
                }
            }
        };
    }
    match status {
        401 => "Belum login atau sesi berakhir (401) — login ulang dengan akun yang berrole admin.".into(),
        403 => "Izin ditolak (403) — role akun ini tidak boleh melakukan mutasi stok.".into(),
        404 => "Data tidak ditemukan (404) — periksa SKU/lokasi lalu coba lagi.".into(),
        400 => "Permintaan ditolak server (400) — periksa isian form.".into(),
        500..=599 => format!("Server salak bermasalah (HTTP {status}) — coba lagi, bila tetap hubungi admin."),
        _ => format!("HTTP {status}"),
    }
}

/// Validasi form adjustment sebelum POST (delta bertanda, tiket #15).
/// Mengembalikan (sku, delta, location) yang sudah di-trim.
fn validate_adjust(sku: &str, delta: &str, location: &str) -> Result<(String, i64, String), String> {
    let sku = sku.trim().to_string();
    if sku.is_empty() {
        return Err("SKU wajib dipilih dari daftar / diisi — ketik di kolom Search SKU lalu Enter.".into());
    }
    let delta: i64 = delta
        .trim()
        .parse()
        .map_err(|_| "Delta harus angka bertanda, mis. 5 (tambah) atau -2 (kurang).".to_string())?;
    if delta == 0 {
        return Err("Delta tidak boleh 0 — isi angka koreksi, mis. 5 atau -2.".into());
    }
    let location = location.trim().to_string();
    if location.is_empty() {
        return Err("Lokasi wajib diisi (mis. 1 atau nama lokasi gudang).".into());
    }
    Ok((sku, delta, location))
}

/// Bangun counts POST /opname dari baris sheet: hanya baris yang
/// qty fisiknya diisi yang dikirim; baris kosong = tidak diubah.
fn build_opname_counts(rows: &[OpnameRow]) -> Result<Vec<(String, i64)>, String> {
    let mut counts = Vec::new();
    for row in rows {
        let raw = row.qty_physical.trim();
        if raw.is_empty() {
            continue;
        }
        let qty: i64 = raw.parse().map_err(|_| {
            format!(
                "Qty fisik {} bukan angka: '{raw}' — isi bilangan bulat >= 0.",
                row.sku
            )
        })?;
        if qty < 0 {
            return Err(format!("Qty fisik {} tidak boleh negatif: {qty}.", row.sku));
        }
        counts.push((row.sku.clone(), qty));
    }
    if counts.is_empty() {
        return Err("Belum ada qty fisik yang diisi — ketik angka di baris yang dihitung.".into());
    }
    Ok(counts)
}

/// Ringkasan varians untuk layar konfirmasi opname:
/// (baris terhitung, baris berubah, total delta).
fn opname_variance(rows: &[OpnameRow]) -> (usize, usize, i64) {
    let (counted, changed, total) = rows.iter().fold((0usize, 0usize, 0i64), |acc, r| {
        match r.qty_physical.trim().parse::<i64>() {
            Ok(physical) => {
                let delta = physical.saturating_sub(r.qty_system);
                (
                    acc.0 + 1,
                    acc.1 + usize::from(delta != 0),
                    acc.2.saturating_add(delta),
                )
            }
            Err(_) => acc,
        }
    });
    (counted, changed, total)
}

/// ID opname baru (idempotency key klien, tiket #16) dari waktu +
/// pid — unik per pengiriman tanpa dependensi uuid.
fn make_opname_id_at(unix_secs: u64, millis: u32, pid: u32) -> String {
    format!("opname-{unix_secs}-{millis:03}-{pid}")
}

fn new_opname_id() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    make_opname_id_at(now.as_secs(), now.subsec_millis(), std::process::id())
}

#[derive(Debug, Clone)]
struct App {
    // Auth
    token: Option<String>,
    login_email: String,
    login_password: String,
    login_error: String,
    login_focus: LoginFocus,

    // Nav
    tabs: Vec<&'static str>,
    active_tab: usize,

    // Stock In form
    si_sku: String,
    si_qty: String,
    si_wh: String,
    si_ref: String,
    si_status: String,
    si_focus: FormFocus,

    // Stock Out form
    so_sku: String,
    so_qty: String,
    so_wh: String,
    so_ref: String,
    so_status: String,
    so_focus: FormFocus,

    // Check inventory
    ck_sku: String,
    ck_items: Vec<CheckItem>,
    ck_status: String,

    // Focus on CRUD screen
    input_mode: InputMode,

    // Transactions
    txn_rows: Vec<TransactionRow>,
    txn_scroll: usize,
    txn_status: String,

    // Categories
    cat_rows: Vec<CategoryRow>,
    cat_scroll: usize,
    cat_status: String,
    cat_mode: CategoryMode,
    cat_name: String,
    cat_selected: Option<i32>,

    // Warehouses
    wh_rows: Vec<WarehouseRow>,
    wh_scroll: usize,
    wh_status: String,
    wh_mode: WhMode,
    wh_name: String,
    wh_location: String,
    wh_focus: WhFormFocus,
    wh_selected: Option<i32>,

    // Products (browse)
    pr_rows: Vec<ProductRow>,
    pr_scroll: usize,
    pr_status: String,
    pr_search: String,
    pr_mode: PrMode,
    pr_selected: Option<i32>,
    pr_form_sku: String,
    pr_form_name: String,
    pr_form_price: String,
    pr_form_cost: String,
    pr_form_cat: String,
    pr_form_desc: String,
    pr_form_focus: PrFormFocus,

    // Adjustment (salak POST /stock-adjust, tiket #15/#2)
    adj_search: String,
    adj_skus: Vec<KnownSkuRow>,
    adj_selected_sku: Option<String>,
    adj_delta: String,
    adj_location: String,
    adj_reference: String,
    adj_notes: String,
    adj_status: String,
    adj_focus: AdjFocus,

    // Opname-lite (salak GET /opname-sheet + POST /opname, tiket #16/#2)
    op_location: String,
    op_rows: Vec<OpnameRow>,
    op_selected: usize,
    op_status: String,
    op_mode: OpMode,
    op_opname_id: String,
}

#[derive(Debug, Clone, PartialEq)]
enum LoginFocus {
    Email,
    Password,
    Button,
}

#[derive(Debug, Clone, PartialEq)]
enum FormFocus {
    Sku,
    Qty,
    Warehouse,
    Reference,
    Button,
}

#[derive(Debug, Clone, PartialEq)]
enum InputMode {
    Normal,
    Editing,
}

#[derive(Debug, Clone)]
struct CheckItem {
    sku: String,
    product_name: Option<String>,
    variant_label: Option<String>,
    location: String,
    qty: i64,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[allow(dead_code)]
struct KnownSkuRow {
    sku: String,
    status: Option<String>,
    product_name: Option<String>,
    variant_label: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[allow(dead_code)]
struct OpnameSheetRow {
    sku: String,
    qty_system: i64,
    product_name: Option<String>,
    variant_label: Option<String>,
}

#[derive(Debug, Clone)]
struct OpnameRow {
    sku: String,
    product_name: Option<String>,
    variant_label: Option<String>,
    qty_system: i64,
    qty_physical: String,
}

#[derive(Debug, Clone, PartialEq)]
enum AdjFocus {
    Search,
    Delta,
    Location,
    Reference,
    Notes,
    Button,
}

#[derive(Debug, Clone, PartialEq)]
enum OpMode {
    Setup,
    Counting,
    Confirm,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[allow(dead_code)]
struct TransactionRow {
    id: i32,
    product_id: i32,
    warehouse_id: i32,
    delta_qty: serde_json::Number,
    reference_id: Option<String>,
    notes: Option<String>,
    created_at: String,
    product_name: Option<String>,
    #[serde(default)]
    variant_label: Option<String>,
    sku: Option<String>,
    #[serde(default)]
    location_from: Option<String>,
    #[serde(default)]
    location_to: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[allow(dead_code)]
struct CategoryRow {
    id: i32,
    name: String,
    slug: String,
}

#[derive(Debug, Clone, PartialEq)]
enum CategoryMode {
    Browse,
    Create,
    Edit(i32),
    DeleteConfirm(i32, String),
}

#[derive(Debug, Clone, serde::Deserialize)]
#[allow(dead_code)]
struct WarehouseRow {
    id: i32,
    name: String,
    location: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
enum WhFormFocus {
    Name,
    Location,
}

#[derive(Debug, Clone, PartialEq)]
enum WhMode {
    Browse,
    Create,
    Edit(i32),
    DeleteConfirm(i32, String),
}

#[derive(Debug, Clone, serde::Deserialize)]
#[allow(dead_code)]
struct ProductRow {
    id: i32,
    sku: String,
    name: String,
    price: serde_json::Number,
    category_name: Option<String>,
    is_active: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum PrMode {
    Browse,
    Detail,
    Create,
    Edit(i32),
    DeleteConfirm(i32, String),
}

#[derive(Debug, Clone, PartialEq)]
enum PrFormFocus {
    Sku,
    Name,
    Price,
    CostPrice,
    CategoryId,
    Desc,
}

impl App {
    fn new() -> Self {
        Self {
            // Token bisa dipasok operator via env (SALAK_TOKEN) untuk
            // salak tanpa IAM / sesi eksternal; tanpa itu token diisi
            // dari layar login (lihat handle_login_key).
            token: std::env::var("SALAK_TOKEN")
                .ok()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty()),
            login_email: String::new(),
            login_password: String::new(),
            login_error: String::new(),
            login_focus: LoginFocus::Email,
            tabs: vec!["Stock In", "Stock Out", "Check", "Transactions", "Categories", "Warehouses", "Products", "Adjustment", "Opname"],
            active_tab: 0,
            si_sku: String::new(),
            si_qty: String::new(),
            si_wh: String::new(),
            si_ref: String::new(),
            si_status: String::new(),
            si_focus: FormFocus::Sku,
            so_sku: String::new(),
            so_qty: String::new(),
            so_wh: String::new(),
            so_ref: String::new(),
            so_status: String::new(),
            so_focus: FormFocus::Sku,
            ck_sku: String::new(),
            ck_items: vec![],
            ck_status: String::new(),
            input_mode: InputMode::Normal,
            txn_rows: vec![],
            txn_scroll: 0,
            txn_status: String::new(),
            cat_rows: vec![],
            cat_scroll: 0,
            cat_status: String::new(),
            cat_mode: CategoryMode::Browse,
            cat_name: String::new(),
            cat_selected: None,
            wh_rows: vec![],
            wh_scroll: 0,
            wh_status: String::new(),
            wh_mode: WhMode::Browse,
            wh_name: String::new(),
            wh_location: String::new(),
            wh_focus: WhFormFocus::Name,
            wh_selected: None,
            pr_rows: vec![],
            pr_scroll: 0,
            pr_status: String::new(),
            pr_search: String::new(),
            pr_mode: PrMode::Browse,
            pr_selected: None,
            pr_form_sku: String::new(),
            pr_form_name: String::new(),
            pr_form_price: String::new(),
            pr_form_cost: String::new(),
            pr_form_cat: String::new(),
            pr_form_desc: String::new(),
            pr_form_focus: PrFormFocus::Sku,
            adj_search: String::new(),
            adj_skus: vec![],
            adj_selected_sku: None,
            adj_delta: String::new(),
            adj_location: String::new(),
            adj_reference: String::new(),
            adj_notes: String::new(),
            adj_status: String::new(),
            adj_focus: AdjFocus::Search,
            op_location: String::new(),
            op_rows: vec![],
            op_selected: 0,
            op_status: String::new(),
            op_mode: OpMode::Setup,
            op_opname_id: String::new(),
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Load .env if present (ignore error if not found)
    let _ = dotenvy::dotenv();

    let app = App::new();
    let res = run_app(&mut terminal, app).await;

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    if let Err(e) = res {
        eprintln!("{e:?}");
    }
    Ok(())
}

async fn run_app<B: Backend>(terminal: &mut Terminal<B>, mut app: App) -> anyhow::Result<()>
where
    <B as Backend>::Error: Send + Sync + 'static,
{
    loop {
        terminal.draw(|f| ui(f, &mut app))?;

        if let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            if app.token.is_none() {
                handle_login_key(&mut app, key.code).await;
            } else {
                handle_main_key(&mut app, key.code).await?;
            }
        }
    }
}

async fn handle_login_key(app: &mut App, key: KeyCode) {
    match key {
        KeyCode::Tab => {
            app.login_focus = match app.login_focus {
                LoginFocus::Email => LoginFocus::Password,
                LoginFocus::Password => LoginFocus::Button,
                LoginFocus::Button => LoginFocus::Email,
            };
        }
        KeyCode::BackTab => {
            app.login_focus = match app.login_focus {
                LoginFocus::Email => LoginFocus::Button,
                LoginFocus::Password => LoginFocus::Email,
                LoginFocus::Button => LoginFocus::Password,
            };
        }
        KeyCode::Char(c) => match app.login_focus {
            LoginFocus::Email => app.login_email.push(c),
            LoginFocus::Password => app.login_password.push(c),
            _ => {}
        },
        KeyCode::Backspace => match app.login_focus {
            LoginFocus::Email => {
                app.login_email.pop();
            }
            LoginFocus::Password => {
                app.login_password.pop();
            }
            _ => {}
        },
        KeyCode::Enter => {
            if !app.login_email.trim().is_empty() && !app.login_password.is_empty() {
                app.login_error.clear();
                let email = app.login_email.clone();
                let password = app.login_password.clone();
                // Token hasil login kini benar-benar disimpan ke app
                // (sebelumnya hanya di-eprintln dari task lepas, jadi
                // TUI tak pernah lolos layar login — lihat duwet#1).
                match login(&email, &password).await {
                    Ok(token) => {
                        app.token = Some(token);
                        app.login_password.clear();
                    }
                    Err(e) => {
                        app.login_error = e;
                    }
                }
            }
        }
        KeyCode::Esc => {
            app.login_email.clear();
            app.login_password.clear();
        }
        _ => {}
    }
}

async fn login(_email: &str, _password: &str) -> Result<String, String> {
    let client = reqwest::Client::new();
    let res = client
        .post(format!("{}/auth/login", salak_url()))
        .json(&serde_json::json!({
            "email": _email,
            "password": _password,
        }))
        .send()
        .await
        .map_err(|e| e.to_string())?;

    let status = res.status().as_u16();
    let text = res.text().await.map_err(|e| e.to_string())?;
    if (200..300).contains(&status) {
        let body: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        body["access_token"]
            .as_str()
            .map(String::from)
            .ok_or("Respons login salak tidak berisi access_token.".into())
    } else {
        Err(human_error(status, &text))
    }
}

/// Di tab Adjustment/Opname saat mode edit, digit adalah isi form
/// (delta "-8", qty fisik "8"), bukan pintasan pindah tab. Esc
/// mengembalikan mode Normal agar digit bisa pindah tab lagi.
fn editing_new_tab(app: &App) -> bool {
    app.input_mode == InputMode::Editing && matches!(app.active_tab, 7 | 8)
}

async fn handle_main_key(app: &mut App, key: KeyCode) -> anyhow::Result<()> {
    match key {
        KeyCode::Char('1') if !editing_new_tab(app) => app.active_tab = 0,
        KeyCode::Char('2') if !editing_new_tab(app) => app.active_tab = 1,
        KeyCode::Char('3') if !editing_new_tab(app) => app.active_tab = 2,
        KeyCode::Char('4') if !editing_new_tab(app) => app.active_tab = 3,
        KeyCode::Char('5') if !editing_new_tab(app) => {
            app.active_tab = 4;
            if app.cat_rows.is_empty() {
                fetch_categories(app).await?;
            }
        }
        KeyCode::Char('6') if !editing_new_tab(app) => {
            app.active_tab = 5;
            if app.wh_rows.is_empty() {
                fetch_warehouses(app).await?;
            }
        }
        KeyCode::Char('7') if !editing_new_tab(app) => {
            app.active_tab = 6;
            if app.pr_rows.is_empty() {
                search_products(app).await?;
            }
        }
        KeyCode::Char('8') if !editing_new_tab(app) => {
            app.active_tab = 7;
            // Langsung mode edit: fokus awal Search, dan digit pertama
            // (mis. SKU berawalan angka) harus mengetik, bukan pindah
            // tab. Esc mengembalikan mode Normal untuk pindah tab.
            app.input_mode = InputMode::Editing;
            if app.adj_skus.is_empty() {
                fetch_known_skus(app).await?;
            }
        }
        KeyCode::Char('9') if !editing_new_tab(app) => {
            app.active_tab = 8;
            app.input_mode = InputMode::Editing;
            if matches!(app.op_mode, OpMode::Counting | OpMode::Confirm) && app.op_rows.is_empty() {
                app.op_mode = OpMode::Setup;
            }
        }
        KeyCode::Tab => {
            if app.input_mode == InputMode::Normal {
                app.input_mode = InputMode::Editing;
            }
            if app.active_tab == 5 {
                app.wh_focus = match app.wh_focus {
                    WhFormFocus::Name => WhFormFocus::Location,
                    WhFormFocus::Location => WhFormFocus::Name,
                };
                return Ok(());
            }
            if app.active_tab == 6 && matches!(app.pr_mode, PrMode::Create | PrMode::Edit(_)) {
                app.pr_form_focus = match app.pr_form_focus {
                    PrFormFocus::Sku => PrFormFocus::Name,
                    PrFormFocus::Name => PrFormFocus::Price,
                    PrFormFocus::Price => PrFormFocus::CostPrice,
                    PrFormFocus::CostPrice => PrFormFocus::CategoryId,
                    PrFormFocus::CategoryId => PrFormFocus::Desc,
                    PrFormFocus::Desc => PrFormFocus::Sku,
                };
                return Ok(());
            }
            if app.active_tab == 7 {
                app.adj_focus = match app.adj_focus {
                    AdjFocus::Search => AdjFocus::Delta,
                    AdjFocus::Delta => AdjFocus::Location,
                    AdjFocus::Location => AdjFocus::Reference,
                    AdjFocus::Reference => AdjFocus::Notes,
                    AdjFocus::Notes => AdjFocus::Button,
                    AdjFocus::Button => AdjFocus::Search,
                };
                return Ok(());
            }
            if app.active_tab == 8 {
                // Tab = bolak-balik isi lokasi (Setup) <-> hitung (Counting).
                if app.op_mode == OpMode::Counting {
                    app.op_mode = OpMode::Setup;
                } else if app.op_mode == OpMode::Setup && !app.op_rows.is_empty() {
                    app.op_mode = OpMode::Counting;
                }
                return Ok(());
            }
            let focus = match app.active_tab {
                0 => &mut app.si_focus,
                1 => &mut app.so_focus,
                _ => return Ok(()),
            };
            *focus = match *focus {
                FormFocus::Sku => FormFocus::Qty,
                FormFocus::Qty => FormFocus::Warehouse,
                FormFocus::Warehouse => FormFocus::Reference,
                FormFocus::Reference => FormFocus::Button,
                FormFocus::Button => FormFocus::Sku,
            };
        }
        KeyCode::BackTab => {
            if app.active_tab == 5 {
                app.wh_focus = match app.wh_focus {
                    WhFormFocus::Name => WhFormFocus::Location,
                    WhFormFocus::Location => WhFormFocus::Name,
                };
                return Ok(());
            }
            if app.active_tab == 6 && matches!(app.pr_mode, PrMode::Create | PrMode::Edit(_)) {
                app.pr_form_focus = match app.pr_form_focus {
                    PrFormFocus::Sku => PrFormFocus::Desc,
                    PrFormFocus::Name => PrFormFocus::Sku,
                    PrFormFocus::Price => PrFormFocus::Name,
                    PrFormFocus::CostPrice => PrFormFocus::Price,
                    PrFormFocus::CategoryId => PrFormFocus::CostPrice,
                    PrFormFocus::Desc => PrFormFocus::CategoryId,
                };
                return Ok(());
            }
            if app.active_tab == 7 {
                app.adj_focus = match app.adj_focus {
                    AdjFocus::Search => AdjFocus::Button,
                    AdjFocus::Delta => AdjFocus::Search,
                    AdjFocus::Location => AdjFocus::Delta,
                    AdjFocus::Reference => AdjFocus::Location,
                    AdjFocus::Notes => AdjFocus::Reference,
                    AdjFocus::Button => AdjFocus::Notes,
                };
                return Ok(());
            }
            if app.active_tab == 8 {
                if app.op_mode == OpMode::Counting {
                    app.op_mode = OpMode::Setup;
                } else if app.op_mode == OpMode::Setup && !app.op_rows.is_empty() {
                    app.op_mode = OpMode::Counting;
                }
                return Ok(());
            }
            let focus = match app.active_tab {
                0 => &mut app.si_focus,
                1 => &mut app.so_focus,
                _ => return Ok(()),
            };
            *focus = match *focus {
                FormFocus::Sku => FormFocus::Button,
                FormFocus::Qty => FormFocus::Sku,
                FormFocus::Warehouse => FormFocus::Qty,
                FormFocus::Reference => FormFocus::Warehouse,
                FormFocus::Button => FormFocus::Reference,
            };
        }
        KeyCode::Esc => {
            app.input_mode = InputMode::Normal;
            if app.active_tab == 4 {
                app.cat_mode = CategoryMode::Browse;
                app.cat_name.clear();
            }
            if app.active_tab == 5 {
                app.wh_mode = WhMode::Browse;
                app.wh_name.clear();
                app.wh_location.clear();
            }
            if app.active_tab == 6 {
                app.pr_mode = PrMode::Browse;
                app.pr_form_sku.clear();
                app.pr_form_name.clear();
                app.pr_form_price.clear();
                app.pr_form_cost.clear();
                app.pr_form_cat.clear();
                app.pr_form_desc.clear();
            }
            if app.active_tab == 8 {
                // Esc mundur satu langkah di opname; di Setup = bersihkan
                // lokasi (input_mode sudah Normal dari atas arm ini).
                match app.op_mode {
                    OpMode::Confirm => {
                        app.op_mode = OpMode::Counting;
                        app.input_mode = InputMode::Editing;
                    }
                    OpMode::Counting => {
                        app.op_mode = OpMode::Setup;
                        app.input_mode = InputMode::Editing;
                    }
                    OpMode::Setup => {
                        app.op_location.clear();
                    }
                }
            }
        }
        KeyCode::Enter => match app.active_tab {
            0 => {
                if matches!(app.si_focus, FormFocus::Button) {
                    stock_in(app).await?;
                }
            }
            1 => {
                if matches!(app.so_focus, FormFocus::Button) {
                    stock_out(app).await?;
                }
            }
            2 => {
                check_inventory(app).await?;
            }
            3 => {
                fetch_transactions(app).await?;
            },
            4 => match app.cat_mode.clone() {
                CategoryMode::Browse => {
                    if let Some(id) = app.cat_selected {
                        if let Some(cat) = app.cat_rows.iter().find(|c| c.id == id) {
                            app.cat_name = cat.name.clone();
                            app.cat_mode = CategoryMode::Edit(id);
                        }
                    } else if app.cat_rows.is_empty() {
                        fetch_categories(app).await?;
                    }
                }
                CategoryMode::Create => {
                    create_category(app).await?;
                }
                CategoryMode::Edit(_) => {
                    update_category(app).await?;
                }
                CategoryMode::DeleteConfirm(_id, _name) => {
                    delete_category(app).await?;
                }
            },
            5 => match app.wh_mode.clone() {
                WhMode::Browse => {
                    if let Some(id) = app.wh_selected {
                        if let Some(wh) = app.wh_rows.iter().find(|w| w.id == id) {
                            app.wh_name = wh.name.clone();
                            app.wh_location = wh.location.clone().unwrap_or_default();
                            app.wh_mode = WhMode::Edit(id);
                        }
                    } else if app.wh_rows.is_empty() {
                        fetch_warehouses(app).await?;
                    }
                }
                WhMode::Create => {
                    create_warehouse(app).await?;
                }
                WhMode::Edit(_) => {
                    update_warehouse(app).await?;
                }
                WhMode::DeleteConfirm(_id, _name) => {
                    delete_warehouse(app).await?;
                }
            },
            6 => {
                match app.pr_mode.clone() {
                    PrMode::Browse => {
                        if app.pr_rows.is_empty() {
                            search_products(app).await?;
                        } else if app.pr_selected.is_some() {
                            app.pr_mode = PrMode::Detail;
                        }
                    }
                    PrMode::Create => {
                        create_product(app).await?;
                    }
                    PrMode::Edit(_) => {
                        update_product(app).await?;
                    }
                    PrMode::DeleteConfirm(_, _) => {
                        delete_product(app).await?;
                    }
                    _ => {}
                }
            }
            7 => {
                if matches!(app.adj_focus, AdjFocus::Search) {
                    confirm_adj_sku(app);
                } else if matches!(app.adj_focus, AdjFocus::Button) {
                    submit_adjust(app).await?;
                }
            }
            8 => match app.op_mode.clone() {
                OpMode::Setup => {
                    fetch_opname_sheet(app).await?;
                }
                OpMode::Counting => match build_opname_counts(&app.op_rows) {
                    Ok(_) => {
                        app.op_opname_id = new_opname_id();
                        app.op_mode = OpMode::Confirm;
                        app.op_status = "Periksa varians, Enter = kirim opname, Esc = kembali hitung".into();
                    }
                    Err(msg) => {
                        app.op_status = format!("ERR: {msg}");
                    }
                },
                OpMode::Confirm => {
                    submit_opname(app).await?;
                }
            },
            _ => {}
        },
        KeyCode::Up => {
            if app.active_tab == 3 && app.txn_scroll > 0 {
                app.txn_scroll -= 1;
            }
            if app.active_tab == 4 && app.cat_scroll > 0 {
                app.cat_scroll -= 1;
            }
            if app.active_tab == 5 && app.wh_scroll > 0 {
                app.wh_scroll -= 1;
            }
            if app.active_tab == 6 && app.pr_scroll > 0 {
                app.pr_scroll -= 1;
            }
            if app.active_tab == 7 {
                move_adj_selection(app, -1);
            }
            if app.active_tab == 8 && app.op_selected > 0 {
                app.op_selected -= 1;
            }
        }
        KeyCode::Down => {
            if app.active_tab == 3 {
                app.txn_scroll += 1;
            }
            if app.active_tab == 4 {
                app.cat_scroll += 1;
            }
            if app.active_tab == 5 {
                app.wh_scroll += 1;
            }
            if app.active_tab == 6 {
                app.pr_scroll += 1;
            }
            if app.active_tab == 7 {
                move_adj_selection(app, 1);
            }
            if app.active_tab == 8
                && !app.op_rows.is_empty()
                && app.op_selected + 1 < app.op_rows.len()
            {
                app.op_selected += 1;
            }
        }
        KeyCode::Char(c) => {
            if app.input_mode == InputMode::Normal {
                app.input_mode = InputMode::Editing;
            }
            match app.active_tab {
                0 => push_field(
                    &mut app.si_sku,
                    &mut app.si_qty,
                    &mut app.si_wh,
                    &mut app.si_ref,
                    &app.si_focus,
                    c,
                ),
                1 => push_field(
                    &mut app.so_sku,
                    &mut app.so_qty,
                    &mut app.so_wh,
                    &mut app.so_ref,
                    &app.so_focus,
                    c,
                ),
                2 => app.ck_sku.push(c),
                4 => match app.cat_mode {
                    CategoryMode::Create | CategoryMode::Edit(_) => {
                        app.cat_name.push(c);
                    }
                    _ => {
                        if c == 'n' {
                            app.cat_mode = CategoryMode::Create;
                            app.cat_name.clear();
                        } else if c == 'd'
                            && let Some(id) = app.cat_selected
                            && let Some(cat) = app.cat_rows.iter().find(|r| r.id == id)
                        {
                            app.cat_mode = CategoryMode::DeleteConfirm(id, cat.name.clone());
                        }
                    }
                },
                5 => match app.wh_mode {
                    WhMode::Create | WhMode::Edit(_) => {
                        match app.wh_focus {
                            WhFormFocus::Name => app.wh_name.push(c),
                            WhFormFocus::Location => app.wh_location.push(c),
                        }
                    }
                    _ => {
                        if c == 'n' {
                            app.wh_mode = WhMode::Create;
                            app.wh_name.clear();
                            app.wh_location.clear();
                        } else if c == 'd'
                            && let Some(id) = app.wh_selected
                            && let Some(wh) = app.wh_rows.iter().find(|r| r.id == id)
                        {
                            app.wh_mode = WhMode::DeleteConfirm(id, wh.name.clone());
                        }
                    }
                },
                6 => {
                    match app.pr_mode {
                        PrMode::Browse => {
                            if c == 'n' {
                                app.pr_mode = PrMode::Create;
                                app.pr_form_sku.clear();
                                app.pr_form_name.clear();
                                app.pr_form_price.clear();
                                app.pr_form_cost.clear();
                                app.pr_form_cat.clear();
                                app.pr_form_desc.clear();
                                app.pr_form_focus = PrFormFocus::Sku;
                            } else if c == 'e'
                                && let Some(id) = app.pr_selected
                                && let Some(pr) = app.pr_rows.iter().find(|r| r.id == id)
                            {
                                app.pr_form_sku = pr.sku.clone();
                                app.pr_form_name = pr.name.clone();
                                app.pr_mode = PrMode::Edit(id);
                                app.pr_form_focus = PrFormFocus::Sku;
                            } else if c == 'd'
                                && let Some(id) = app.pr_selected
                                && let Some(pr) = app.pr_rows.iter().find(|r| r.id == id)
                            {
                                app.pr_mode = PrMode::DeleteConfirm(id, pr.name.clone());
                            } else {
                                app.pr_search.push(c);
                            }
                        }
                        PrMode::Create | PrMode::Edit(_) => {
                            match app.pr_form_focus {
                                PrFormFocus::Sku => app.pr_form_sku.push(c),
                                PrFormFocus::Name => app.pr_form_name.push(c),
                                PrFormFocus::Price => app.pr_form_price.push(c),
                                PrFormFocus::CostPrice => app.pr_form_cost.push(c),
                                PrFormFocus::CategoryId => app.pr_form_cat.push(c),
                                PrFormFocus::Desc => app.pr_form_desc.push(c),
                            }
                        }
                        _ => {}
                    }
                }
                7 => adj_push_char(app, c),
                8 => op_push_char(app, c),
                _ => {}
            }
        }
        KeyCode::Backspace => match app.active_tab {
            0 => pop_field(
                &mut app.si_sku,
                &mut app.si_qty,
                &mut app.si_wh,
                &mut app.si_ref,
                &app.si_focus,
            ),
            1 => pop_field(
                &mut app.so_sku,
                &mut app.so_qty,
                &mut app.so_wh,
                &mut app.so_ref,
                &app.so_focus,
            ),
            2 => {
                app.ck_sku.pop();
            }
            4 => {
                app.cat_name.pop();
            }
            5 => {
                match app.wh_focus {
                    WhFormFocus::Name => app.wh_name.pop(),
                    WhFormFocus::Location => app.wh_location.pop(),
                };
            }
            6 => {
                match app.pr_mode {
                    PrMode::Create | PrMode::Edit(_) => {
                        match app.pr_form_focus {
                            PrFormFocus::Sku => app.pr_form_sku.pop(),
                            PrFormFocus::Name => app.pr_form_name.pop(),
                            PrFormFocus::Price => app.pr_form_price.pop(),
                            PrFormFocus::CostPrice => app.pr_form_cost.pop(),
                            PrFormFocus::CategoryId => app.pr_form_cat.pop(),
                            PrFormFocus::Desc => app.pr_form_desc.pop(),
                        };
                    }
                    _ => {
                        app.pr_search.pop();
                    }
                }
            }
            7 => adj_pop_char(app),
            8 => op_pop_char(app),
            _ => {}
        },
        _ => {}
    }
    Ok(())
}

fn push_field(
    sku: &mut String,
    qty: &mut String,
    wh: &mut String,
    rf: &mut String,
    focus: &FormFocus,
    c: char,
) {
    match focus {
        FormFocus::Sku => sku.push(c),
        FormFocus::Qty => qty.push(c),
        FormFocus::Warehouse => wh.push(c),
        FormFocus::Reference => rf.push(c),
        _ => {}
    }
}

fn pop_field(
    sku: &mut String,
    qty: &mut String,
    wh: &mut String,
    rf: &mut String,
    focus: &FormFocus,
) {
    match focus {
        FormFocus::Sku => {
            sku.pop();
        }
        FormFocus::Qty => {
            qty.pop();
        }
        FormFocus::Warehouse => {
            wh.pop();
        }
        FormFocus::Reference => {
            rf.pop();
        }
        _ => {}
    }
}

/// SKU dikenal yang cocok dengan kata cari adjustment (sku, nama
/// produk, atau label varian — tak sensitif huruf besar/kecil).
fn adj_filtered(app: &App) -> Vec<&KnownSkuRow> {
    let q = app.adj_search.trim().to_lowercase();
    app.adj_skus
        .iter()
        .filter(|r| {
            q.is_empty()
                || r.sku.to_lowercase().contains(&q)
                || r.product_name
                    .as_deref()
                    .is_some_and(|n| n.to_lowercase().contains(&q))
                || r.variant_label
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(&q))
        })
        .collect()
}

fn ensure_adj_selection(app: &mut App) {
    let filtered: Vec<String> = adj_filtered(app).iter().map(|r| r.sku.clone()).collect();
    let selected_ok = app
        .adj_selected_sku
        .as_ref()
        .is_some_and(|s| filtered.contains(s));
    if !selected_ok {
        app.adj_selected_sku = filtered.first().cloned();
    }
}

fn move_adj_selection(app: &mut App, delta: i32) {
    let filtered: Vec<String> = adj_filtered(app).iter().map(|r| r.sku.clone()).collect();
    if filtered.is_empty() {
        return;
    }
    let cur = app
        .adj_selected_sku
        .as_ref()
        .and_then(|s| filtered.iter().position(|x| x == s))
        .unwrap_or(0);
    let next = (cur as i32 + delta).clamp(0, filtered.len() as i32 - 1) as usize;
    app.adj_selected_sku = Some(filtered[next].clone());
}

/// Enter di kolom Search: kunci SKU terpilih (atau teks apa adanya
/// bila katalog salak kosong) lalu lanjut ke kolom Delta.
fn confirm_adj_sku(app: &mut App) {
    ensure_adj_selection(app);
    if app.adj_selected_sku.is_none() {
        let typed = app.adj_search.trim().to_string();
        if typed.is_empty() {
            app.adj_status =
                "ERR: Pilih SKU dulu — ketik untuk menyaring daftar SKU dikenal, ↑↓ untuk memilih.".into();
            return;
        }
        app.adj_selected_sku = Some(typed);
    }
    app.adj_focus = AdjFocus::Delta;
    app.input_mode = InputMode::Editing;
}

fn adj_push_char(app: &mut App, c: char) {
    match app.adj_focus {
        AdjFocus::Search => {
            app.adj_search.push(c);
            ensure_adj_selection(app);
        }
        AdjFocus::Delta => {
            if c.is_ascii_digit() || c == '+' || c == '-' {
                app.adj_delta.push(c);
            }
        }
        AdjFocus::Location => app.adj_location.push(c),
        AdjFocus::Reference => app.adj_reference.push(c),
        AdjFocus::Notes => app.adj_notes.push(c),
        AdjFocus::Button => {}
    }
}

fn adj_pop_char(app: &mut App) {
    match app.adj_focus {
        AdjFocus::Search => {
            app.adj_search.pop();
            ensure_adj_selection(app);
        }
        AdjFocus::Delta => {
            app.adj_delta.pop();
        }
        AdjFocus::Location => {
            app.adj_location.pop();
        }
        AdjFocus::Reference => {
            app.adj_reference.pop();
        }
        AdjFocus::Notes => {
            app.adj_notes.pop();
        }
        AdjFocus::Button => {}
    }
}

fn op_push_char(app: &mut App, c: char) {
    match app.op_mode {
        OpMode::Setup => app.op_location.push(c),
        OpMode::Counting => {
            if c.is_ascii_digit()
                && let Some(row) = app.op_rows.get_mut(app.op_selected)
            {
                row.qty_physical.push(c);
            }
        }
        OpMode::Confirm => {}
    }
}

fn op_pop_char(app: &mut App) {
    match app.op_mode {
        OpMode::Setup => {
            app.op_location.pop();
        }
        OpMode::Counting => {
            if let Some(row) = app.op_rows.get_mut(app.op_selected) {
                row.qty_physical.pop();
            }
        }
        OpMode::Confirm => {}
    }
}

async fn stock_in(app: &mut App) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let qty: i32 = app.si_qty.parse().unwrap_or(0);

    let res = client
        .post(format!("{}/stock-in", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({
            "sku": app.si_sku,
            "quantity": qty,
            "warehouse_id": app.si_wh.parse::<i32>().unwrap_or(1),
            "reference_id": app.si_ref,
        }))
        .send()
        .await;

    match res {
        Ok(r) if r.status().is_success() => {
            app.si_status = format!("OK: +{qty} {}", app.si_sku);
            app.si_sku.clear();
            app.si_qty.clear();
            app.si_ref.clear();
        }
        Ok(r) => {
            let status = r.status().as_u16();
            let body = r.text().await.unwrap_or_default();
            app.si_status = format!("ERR: {}", human_error(status, &body));
        }
        Err(e) => app.si_status = format!("ERR: {e}"),
    }
    Ok(())
}

async fn stock_out(app: &mut App) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let qty: i32 = app.so_qty.parse().unwrap_or(0);

    let res = client
        .post(format!("{}/stock-out", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({
            "sku": app.so_sku,
            "quantity": qty,
            "warehouse_id": app.so_wh.parse::<i32>().unwrap_or(1),
            "reference_id": app.so_ref,
        }))
        .send()
        .await;

    match res {
        Ok(r) if r.status().is_success() => {
            app.so_status = format!("OK: -{qty} {}", app.so_sku);
            app.so_sku.clear();
            app.so_qty.clear();
            app.so_ref.clear();
        }
        Ok(r) => {
            let status = r.status().as_u16();
            let body = r.text().await.unwrap_or_default();
            app.so_status = format!("ERR: {}", human_error(status, &body));
        }
        Err(e) => app.so_status = format!("ERR: {e}"),
    }
    Ok(())
}

async fn check_inventory(app: &mut App) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let sku = app.ck_sku.trim().to_string();
    if sku.is_empty() {
        app.ck_items.clear();
        app.ck_status = "ERR: SKU wajib diisi dulu — ketik SKU lalu Enter.".into();
        return Ok(());
    }

    let url = format!("{}/inventory?sku={}", salak_url(), urlencoding(&sku));
    let res = client
        .get(&url)
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await;

    match res {
        Ok(r) if r.status().is_success() => {
            let body: serde_json::Value = r.json().await.unwrap_or_default();
            app.ck_items = body
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|i| CheckItem {
                            sku: i["sku"].as_str().unwrap_or(&sku).into(),
                            // Salak baru: product_name/variant_label (#14);
                            // `name` = toleransi server lama.
                            product_name: i["product_name"]
                                .as_str()
                                .or_else(|| i["name"].as_str())
                                .map(String::from),
                            variant_label: i["variant_label"].as_str().map(String::from),
                            location: i["location"].as_str().unwrap_or("-").into(),
                            qty: i["real_qty"]
                                .as_i64()
                                .or_else(|| i["qty"].as_i64())
                                .unwrap_or(0),
                        })
                        .collect()
                })
                .unwrap_or_default();
            app.ck_status = format!("{} lokasi untuk {}", app.ck_items.len(), sku);
        }
        Ok(r) => {
            let status = r.status().as_u16();
            let body = r.text().await.unwrap_or_default();
            app.ck_items.clear();
            app.ck_status = format!("ERR: {}", human_error(status, &body));
        }
        Err(e) => {
            app.ck_items.clear();
            app.ck_status = format!("ERR: Tidak bisa menghubungi salak ({e})");
        }
    }
    Ok(())
}

async fn fetch_transactions(app: &mut App) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");

    let url = format!("{}/inventory/transactions?limit=50", salak_url());
    let res = client
        .get(&url)
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await;

    match res {
        Ok(r) if r.status().is_success() => {
            match r.json::<Vec<TransactionRow>>().await {
                Ok(rows) => {
                    app.txn_rows = rows;
                    app.txn_scroll = 0;
                    app.txn_status = format!("{} transactions", app.txn_rows.len());
                }
                Err(e) => app.txn_status = format!("Parse err: {e}"),
            }
        }
        Ok(r) => {
            let status = r.status().as_u16();
            let body = r.text().await.unwrap_or_default();
            app.txn_status = format!("ERR: {}", human_error(status, &body));
        }
        Err(e) => app.txn_status = format!("ERR: Tidak bisa menghubungi salak ({e})"),
    }
    Ok(())
}

/// Muat semua SKU dikenal salak (GET /known-skus, paging 500/halaman)
/// untuk pilihan SKU di tab Adjustment.
async fn fetch_known_skus(app: &mut App) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("").to_string();
    let mut rows: Vec<KnownSkuRow> = Vec::new();
    let mut offset = 0usize;
    loop {
        let url = format!("{}/known-skus?limit=500&offset={offset}", salak_url());
        let res = client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await;
        match res {
            Ok(r) if r.status().is_success() => {
                match r.json::<Vec<KnownSkuRow>>().await {
                    Ok(page) => {
                        let n = page.len();
                        rows.extend(page);
                        if n < 500 || rows.len() >= 10_000 {
                            break;
                        }
                        offset += n;
                    }
                    Err(e) => {
                        app.adj_status = format!("ERR: Respons salak tidak terbaca ({e})");
                        return Ok(());
                    }
                }
            }
            Ok(r) => {
                let status = r.status().as_u16();
                let body = r.text().await.unwrap_or_default();
                app.adj_status = format!("ERR: {}", human_error(status, &body));
                return Ok(());
            }
            Err(e) => {
                app.adj_status = format!("ERR: Tidak bisa menghubungi salak ({e})");
                return Ok(());
            }
        }
    }
    app.adj_skus = rows;
    ensure_adj_selection(app);
    app.adj_status = if app.adj_skus.is_empty() {
        "Belum ada SKU dikenal dari katalog — ketik SKU manual di Search lalu Enter.".into()
    } else {
        format!("{} SKU dikenal — ketik untuk menyaring, ↑↓ memilih, Enter lanjut.", app.adj_skus.len())
    };
    Ok(())
}

/// POST /stock-adjust (delta bertanda, tiket #15 salak).
async fn submit_adjust(app: &mut App) -> anyhow::Result<()> {
    ensure_adj_selection(app);
    let sku = app
        .adj_selected_sku
        .clone()
        .unwrap_or_else(|| app.adj_search.trim().to_string());
    let (sku, delta, location) = match validate_adjust(&sku, &app.adj_delta, &app.adj_location) {
        Ok(v) => v,
        Err(msg) => {
            app.adj_status = format!("ERR: {msg}");
            return Ok(());
        }
    };
    let known_name = app
        .adj_skus
        .iter()
        .find(|r| r.sku == sku)
        .map(|r| display_name(r.product_name.as_deref(), r.variant_label.as_deref()));

    let mut payload = serde_json::json!({
        "sku": sku,
        "delta": delta,
        "location": location,
    });
    let reference = app.adj_reference.trim().to_string();
    if !reference.is_empty() {
        payload["reference"] = serde_json::Value::String(reference);
    }
    let notes = app.adj_notes.trim().to_string();
    if !notes.is_empty() {
        payload["notes"] = serde_json::Value::String(notes);
    }

    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let res = client
        .post(format!("{}/stock-adjust", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .json(&payload)
        .send()
        .await;

    match res {
        Ok(r) if r.status().is_success() => {
            let name_suffix = known_name
                .filter(|n| n != "-")
                .map(|n| format!(" — {n}"))
                .unwrap_or_default();
            app.adj_status = format!(
                "OK: adjust {delta:+} {sku}{name_suffix} @ {location}",
            );
            app.adj_delta.clear();
            app.adj_reference.clear();
            app.adj_notes.clear();
            app.adj_focus = AdjFocus::Delta;
        }
        Ok(r) => {
            let status = r.status().as_u16();
            let body = r.text().await.unwrap_or_default();
            app.adj_status = format!("ERR: {}", human_error(status, &body));
        }
        Err(e) => {
            app.adj_status = format!("ERR: Tidak bisa menghubungi salak ({e})");
        }
    }
    Ok(())
}

/// Muat sheet opname satu lokasi (GET /opname-sheet, paging 500/halaman).
async fn fetch_opname_sheet(app: &mut App) -> anyhow::Result<()> {
    let location = app.op_location.trim().to_string();
    if location.is_empty() {
        app.op_status = "ERR: Lokasi wajib diisi dulu (mis. 1 atau nama lokasi gudang), lalu Enter.".into();
        return Ok(());
    }
    // Sheet lama (lokasi lain / hitungan sebelumnya) tidak pernah
    // ditampilkan di bawah lokasi baru, walau fetch ini gagal.
    app.op_rows.clear();
    app.op_selected = 0;
    app.op_mode = OpMode::Setup;

    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("").to_string();
    let mut rows: Vec<OpnameRow> = Vec::new();
    let mut offset = 0usize;
    loop {
        let url = format!(
            "{}/opname-sheet?location={}&limit=500&offset={offset}",
            salak_url(),
            urlencoding(&location)
        );
        let res = client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await;
        match res {
            Ok(r) if r.status().is_success() => {
                match r.json::<Vec<OpnameSheetRow>>().await {
                    Ok(page) => {
                        let n = page.len();
                        rows.extend(page.into_iter().map(|r| OpnameRow {
                            sku: r.sku,
                            product_name: r.product_name,
                            variant_label: r.variant_label,
                            qty_system: r.qty_system,
                            qty_physical: String::new(),
                        }));
                        if n < 500 || rows.len() >= 10_000 {
                            break;
                        }
                        offset += n;
                    }
                    Err(e) => {
                        app.op_status = format!("ERR: Respons salak tidak terbaca ({e})");
                        return Ok(());
                    }
                }
            }
            Ok(r) => {
                let status = r.status().as_u16();
                let body = r.text().await.unwrap_or_default();
                app.op_status = format!("ERR: {}", human_error(status, &body));
                return Ok(());
            }
            Err(e) => {
                app.op_status = format!("ERR: Tidak bisa menghubungi salak ({e})");
                return Ok(());
            }
        }
    }

    if rows.is_empty() {
        app.op_rows.clear();
        app.op_status = format!(
            "ERR: Sheet lokasi {location} kosong — salak belum punya SKU dikenal dari katalog (known_skus kosong)."
        );
        return Ok(());
    }
    app.op_rows = rows;
    app.op_selected = 0;
    app.op_opname_id = new_opname_id();
    app.op_mode = OpMode::Counting;
    app.input_mode = InputMode::Editing;
    app.op_status = format!(
        "{} SKU di sheet {location} — ↑↓ pindah baris, ketik qty fisik, Enter = ringkasan varians.",
        app.op_rows.len()
    );
    Ok(())
}

/// POST /opname (satu tx varians, idempotent per opname_id, tiket #16).
async fn submit_opname(app: &mut App) -> anyhow::Result<()> {
    let counts = match build_opname_counts(&app.op_rows) {
        Ok(c) => c,
        Err(msg) => {
            app.op_status = format!("ERR: {msg}");
            app.op_mode = OpMode::Counting;
            return Ok(());
        }
    };
    if app.op_opname_id.trim().is_empty() {
        app.op_opname_id = new_opname_id();
    }
    let payload = serde_json::json!({
        "opname_id": app.op_opname_id,
        "location": app.op_location.trim(),
        "counts": counts
            .iter()
            .map(|(sku, qty)| serde_json::json!({ "sku": sku, "qty_physical": qty }))
            .collect::<Vec<_>>(),
    });

    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let res = client
        .post(format!("{}/opname", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .json(&payload)
        .send()
        .await;

    match res {
        Ok(r) if r.status().is_success() => {
            let body: serde_json::Value = r.json().await.unwrap_or_default();
            let duplicate = body["duplicate"].as_bool().unwrap_or(false);
            let applied = body["movements_applied"].as_i64().unwrap_or(0);
            let location = app.op_location.trim().to_string();
            if duplicate {
                app.op_status =
                    format!("Opname {} sudah pernah diterapkan (duplicate) — tidak ada movement baru.", app.op_opname_id);
            } else {
                app.op_status =
                    format!("OK: opname terkirim ke {location} — {applied} movement varians diterapkan.");
            }
            app.op_rows.clear();
            app.op_selected = 0;
            app.op_opname_id.clear();
            app.op_mode = OpMode::Setup;
            app.input_mode = InputMode::Editing;
        }
        Ok(r) => {
            let status = r.status().as_u16();
            let body = r.text().await.unwrap_or_default();
            app.op_status = format!("ERR: {}", human_error(status, &body));
        }
        Err(e) => {
            app.op_status = format!("ERR: Tidak bisa menghubungi salak ({e})");
        }
    }
    Ok(())
}

async fn fetch_categories(app: &mut App) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let res = client
        .get(format!("{}/categories", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => {
            match r.json::<Vec<CategoryRow>>().await {
                Ok(rows) => {
                    app.cat_rows = rows;
                    app.cat_scroll = 0;
                    app.cat_status = format!("{} categories", app.cat_rows.len());
                }
                Err(e) => app.cat_status = format!("Parse err: {e}"),
            }
        }
        Ok(r) => app.cat_status = format!("HTTP {}", r.status()),
        Err(e) => app.cat_status = format!("ERR: {e}"),
    }
    Ok(())
}

async fn create_category(app: &mut App) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let name = app.cat_name.trim().to_string();
    if name.is_empty() {
        app.cat_status = "ERR: Name required".into();
        return Ok(());
    }
    let res = client
        .post(format!("{}/categories", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({ "name": name }))
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => {
            app.cat_status = "Created".into();
            app.cat_name.clear();
            app.cat_mode = CategoryMode::Browse;
            fetch_categories(app).await?;
        }
        Ok(r) => {
            let body = r.text().await.unwrap_or_default();
            app.cat_status = format!("ERR: {body}");
        }
        Err(e) => app.cat_status = format!("ERR: {e}"),
    }
    Ok(())
}

async fn update_category(app: &mut App) -> anyhow::Result<()> {
    let id = match app.cat_mode {
        CategoryMode::Edit(id) => id,
        _ => return Ok(()),
    };
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let name = app.cat_name.trim().to_string();
    if name.is_empty() {
        app.cat_status = "ERR: Name required".into();
        return Ok(());
    }
    let res = client
        .put(format!("{}/categories/{id}", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({ "name": name }))
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => {
            app.cat_status = "Updated".into();
            app.cat_name.clear();
            app.cat_mode = CategoryMode::Browse;
            fetch_categories(app).await?;
        }
        Ok(r) => {
            let body = r.text().await.unwrap_or_default();
            app.cat_status = format!("ERR: {body}");
        }
        Err(e) => app.cat_status = format!("ERR: {e}"),
    }
    Ok(())
}

async fn delete_category(app: &mut App) -> anyhow::Result<()> {
    let id = match app.cat_mode {
        CategoryMode::DeleteConfirm(id, _) => id,
        _ => return Ok(()),
    };
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let res = client
        .delete(format!("{}/categories/{id}", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => {
            app.cat_status = "Deleted".into();
            app.cat_mode = CategoryMode::Browse;
            app.cat_selected = None;
            fetch_categories(app).await?;
        }
        Ok(r) => {
            let body = r.text().await.unwrap_or_default();
            app.cat_status = format!("ERR: {body}");
        }
        Err(e) => app.cat_status = format!("ERR: {e}"),
    }
    Ok(())
}

async fn fetch_warehouses(app: &mut App) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let res = client
        .get(format!("{}/warehouses", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => {
            match r.json::<Vec<WarehouseRow>>().await {
                Ok(rows) => {
                    app.wh_rows = rows;
                    app.wh_scroll = 0;
                    app.wh_status = format!("{} warehouses", app.wh_rows.len());
                }
                Err(e) => app.wh_status = format!("Parse err: {e}"),
            }
        }
        Ok(r) => app.wh_status = format!("HTTP {}", r.status()),
        Err(e) => app.wh_status = format!("ERR: {e}"),
    }
    Ok(())
}

async fn create_warehouse(app: &mut App) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let name = app.wh_name.trim().to_string();
    if name.is_empty() {
        app.wh_status = "ERR: Name required".into();
        return Ok(());
    }
    let res = client
        .post(format!("{}/warehouses", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({
            "name": name,
            "location": app.wh_location.trim(),
        }))
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => {
            app.wh_status = "Created".into();
            app.wh_name.clear();
            app.wh_location.clear();
            app.wh_mode = WhMode::Browse;
            fetch_warehouses(app).await?;
        }
        Ok(r) => {
            let body = r.text().await.unwrap_or_default();
            app.wh_status = format!("ERR: {body}");
        }
        Err(e) => app.wh_status = format!("ERR: {e}"),
    }
    Ok(())
}

async fn update_warehouse(app: &mut App) -> anyhow::Result<()> {
    let id = match app.wh_mode {
        WhMode::Edit(id) => id,
        _ => return Ok(()),
    };
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let name = app.wh_name.trim().to_string();
    if name.is_empty() {
        app.wh_status = "ERR: Name required".into();
        return Ok(());
    }
    let res = client
        .put(format!("{}/warehouses/{id}", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({
            "name": name,
            "location": app.wh_location.trim(),
        }))
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => {
            app.wh_status = "Updated".into();
            app.wh_name.clear();
            app.wh_location.clear();
            app.wh_mode = WhMode::Browse;
            fetch_warehouses(app).await?;
        }
        Ok(r) => {
            let body = r.text().await.unwrap_or_default();
            app.wh_status = format!("ERR: {body}");
        }
        Err(e) => app.wh_status = format!("ERR: {e}"),
    }
    Ok(())
}

async fn delete_warehouse(app: &mut App) -> anyhow::Result<()> {
    let id = match app.wh_mode {
        WhMode::DeleteConfirm(id, _) => id,
        _ => return Ok(()),
    };
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let res = client
        .delete(format!("{}/warehouses/{id}", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => {
            app.wh_status = "Deleted".into();
            app.wh_mode = WhMode::Browse;
            app.wh_selected = None;
            fetch_warehouses(app).await?;
        }
        Ok(r) => {
            let body = r.text().await.unwrap_or_default();
            app.wh_status = format!("ERR: {body}");
        }
        Err(e) => app.wh_status = format!("ERR: {e}"),
    }
    Ok(())
}

async fn search_products(app: &mut App) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let q = app.pr_search.trim();
    let url = if q.is_empty() {
        format!("{}/products", salak_url())
    } else {
        format!("{}/products?search={}", salak_url(), urlencoding(q))
    };
    let res = client
        .get(&url)
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => {
            match r.json::<Vec<ProductRow>>().await {
                Ok(rows) => {
                    app.pr_rows = rows;
                    app.pr_scroll = 0;
                    app.pr_status = format!("{} products", app.pr_rows.len());
                }
                Err(e) => app.pr_status = format!("Parse err: {e}"),
            }
        }
        Ok(r) => app.pr_status = format!("HTTP {}", r.status()),
        Err(e) => app.pr_status = format!("ERR: {e}"),
    }
    Ok(())
}

fn urlencoding(s: &str) -> String {
    // Byte-wise agar karakter non-ASCII ter-encode UTF-8 dengan benar.
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            b' ' => "+".to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

async fn delete_product(app: &mut App) -> anyhow::Result<()> {
    let id = match app.pr_mode {
        PrMode::DeleteConfirm(id, _) => id,
        _ => return Ok(()),
    };
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let res = client
        .delete(format!("{}/products/{id}", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => {
            app.pr_status = "Deleted".into();
            app.pr_mode = PrMode::Browse;
            app.pr_selected = None;
            search_products(app).await?;
        }
        Ok(r) => {
            let body = r.text().await.unwrap_or_default();
            app.pr_status = format!("ERR: {body}");
        }
        Err(e) => app.pr_status = format!("ERR: {e}"),
    }
    Ok(())
}

async fn create_product(app: &mut App) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let price: f64 = app.pr_form_price.parse().unwrap_or(0.0);
    let cost_price: f64 = app.pr_form_cost.parse().unwrap_or(0.0);
    let category_id: Option<i32> = match app.pr_form_cat.trim() {
        "" => None,
        s => s.parse().ok(),
    };
    let res = client
        .post(format!("{}/products", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({
            "sku": app.pr_form_sku.trim(),
            "name": app.pr_form_name.trim(),
            "unit": "pcs",
            "price": price,
            "cost_price": cost_price,
            "category_id": category_id,
            "description": app.pr_form_desc.trim(),
            "is_active": true,
        }))
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => {
            app.pr_status = "Created".into();
            app.pr_form_sku.clear();
            app.pr_form_name.clear();
            app.pr_form_price.clear();
            app.pr_form_cost.clear();
            app.pr_form_cat.clear();
            app.pr_form_desc.clear();
            app.pr_mode = PrMode::Browse;
            search_products(app).await?;
        }
        Ok(r) => {
            let body = r.text().await.unwrap_or_default();
            app.pr_status = format!("ERR: {body}");
        }
        Err(e) => app.pr_status = format!("ERR: {e}"),
    }
    Ok(())
}

async fn update_product(app: &mut App) -> anyhow::Result<()> {
    let id = match app.pr_mode {
        PrMode::Edit(id) => id,
        _ => return Ok(()),
    };
    let client = reqwest::Client::new();
    let token = app.token.as_deref().unwrap_or("");
    let price: f64 = app.pr_form_price.parse().unwrap_or(0.0);
    let cost_price: f64 = app.pr_form_cost.parse().unwrap_or(0.0);
    let category_id: Option<i32> = match app.pr_form_cat.trim() {
        "" => None,
        s => s.parse().ok(),
    };
    let res = client
        .put(format!("{}/products/{id}", salak_url()))
        .header("Authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({
            "sku": app.pr_form_sku.trim(),
            "name": app.pr_form_name.trim(),
            "unit": "pcs",
            "price": price,
            "cost_price": cost_price,
            "category_id": category_id,
            "description": app.pr_form_desc.trim(),
            "is_active": true,
        }))
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => {
            app.pr_status = "Updated".into();
            app.pr_form_sku.clear();
            app.pr_form_name.clear();
            app.pr_form_price.clear();
            app.pr_form_cost.clear();
            app.pr_form_cat.clear();
            app.pr_form_desc.clear();
            app.pr_mode = PrMode::Browse;
            search_products(app).await?;
        }
        Ok(r) => {
            let body = r.text().await.unwrap_or_default();
            app.pr_status = format!("ERR: {body}");
        }
        Err(e) => app.pr_status = format!("ERR: {e}"),
    }
    Ok(())
}

fn ui(f: &mut Frame, app: &mut App) {
    if app.token.is_none() {
        login_ui(f, app);
    } else {
        main_ui(f, app);
    }
}

fn login_ui(f: &mut Frame, app: &App) {
    let area = centered_rect(50, 40, f.area());

    let block = Block::default()
        .title(" Duwet — Warehouse Login ")
        .title_alignment(Alignment::Center)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(2)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(1),
            Constraint::Length(3),
        ])
        .split(inner);

    // Email
    let email_style = if matches!(app.login_focus, LoginFocus::Email) {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let email_block = Block::default()
        .title(" Email ")
        .borders(Borders::ALL)
        .style(email_style);
    f.render_widget(
        Paragraph::new(app.login_email.as_str()).block(email_block),
        chunks[0],
    );

    // Password
    let pw_style = if matches!(app.login_focus, LoginFocus::Password) {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let masked: String = app.login_password.chars().map(|_| '•').collect();
    let pw_block = Block::default()
        .title(" Password ")
        .borders(Borders::ALL)
        .style(pw_style);
    f.render_widget(Paragraph::new(masked).block(pw_block), chunks[1]);

    // Error
    if !app.login_error.is_empty() {
        f.render_widget(
            Paragraph::new(app.login_error.as_str()).style(Style::default().fg(Color::Red)),
            chunks[2],
        );
    }

    // Login button
    let btn_style = if matches!(app.login_focus, LoginFocus::Button) {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let btn = Paragraph::new("[ Login ]")
        .block(Block::default().borders(Borders::ALL))
        .style(btn_style)
        .alignment(Alignment::Center);
    f.render_widget(btn, chunks[4]);

    // Help
    let help = Paragraph::new("Tab: next  |  Enter: submit  |  Esc: clear")
        .style(Style::default().fg(Color::DarkGray))
        .alignment(Alignment::Center);
    f.render_widget(help, chunks[3]);
}

fn main_ui(f: &mut Frame, app: &App) {
    let area = f.area();

    // Bar tab: satu baris bila muat, dua baris bila sempit (PC gudang
    // sering 80-120 kolom; 9 tab satu baris akan terpotong).
    let one_line_width: usize = app
        .tabs
        .iter()
        .enumerate()
        .map(|(i, t)| format!(" {t} [{i}] |").len())
        .sum::<usize>()
        + 4;
    let narrow = (one_line_width as u16) > area.width.saturating_sub(2);
    let header_height = if narrow { 4 } else { 3 };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(header_height), Constraint::Min(0)].as_ref())
        .split(area);

    let tab_line = |range: std::ops::Range<usize>| -> Line<'static> {
        let mut spans: Vec<Span<'static>> = Vec::new();
        for i in range {
            let t = app.tabs[i];
            let style = if i == app.active_tab {
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            spans.push(Span::styled(format!(" {t} [{i}] "), style));
            spans.push(Span::raw("|"));
        }
        Line::from(spans)
    };

    if narrow {
        let half = app.tabs.len().div_ceil(2);
        let lines = vec![tab_line(0..half), tab_line(half..app.tabs.len())];
        f.render_widget(
            Paragraph::new(Text::from(lines))
                .block(Block::default().title(" Duwet ").borders(Borders::ALL)),
            chunks[0],
        );
    } else {
        let titles: Vec<Line> = (0..app.tabs.len()).map(|i| tab_line(i..i + 1)).collect();
        let tabs = Tabs::new(titles)
            .block(Block::default().title(" Duwet ").borders(Borders::ALL))
            .highlight_style(Style::default().fg(Color::Cyan))
            .divider("|");
        f.render_widget(tabs, chunks[0]);
    }

    match app.active_tab {
        0 => stock_in_ui(f, app, chunks[1]),
        1 => stock_out_ui(f, app, chunks[1]),
        2 => check_ui(f, app, chunks[1]),
        3 => transactions_ui(f, app, chunks[1]),
        4 => categories_ui(f, app, chunks[1]),
        5 => warehouses_ui(f, app, chunks[1]),
        6 => products_ui(f, app, chunks[1]),
        7 => adjustment_ui(f, app, chunks[1]),
        8 => opname_ui(f, app, chunks[1]),
        _ => {}
    }
}

fn stock_in_ui(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
        ])
        .split(area);

    let fields = [
        ("SKU", app.si_sku.as_str(), &app.si_focus, FormFocus::Sku),
        ("Quantity", app.si_qty.as_str(), &app.si_focus, FormFocus::Qty),
        (
            "Warehouse ID",
            app.si_wh.as_str(),
            &app.si_focus,
            FormFocus::Warehouse,
        ),
        (
            "Reference",
            app.si_ref.as_str(),
            &app.si_focus,
            FormFocus::Reference,
        ),
    ];

    for (i, (label, value, focus, expected)) in fields.iter().enumerate() {
        let style = if **focus == *expected {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        let block = Block::default()
            .title(format!(" {label} "))
            .borders(Borders::ALL)
            .style(style);
        f.render_widget(Paragraph::new(*value).block(block), chunks[i]);
    }

    // Submit button
    let btn_style = if matches!(app.si_focus, FormFocus::Button) {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Green)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let btn = Paragraph::new("[ Stock In ]")
        .block(Block::default().borders(Borders::ALL))
        .style(btn_style)
        .alignment(Alignment::Center);
    f.render_widget(btn, chunks[4]);

    // Status
    let status_style = if app.si_status.starts_with("OK") {
        Style::default().fg(Color::Green)
    } else if app.si_status.starts_with("ERR") {
        Style::default().fg(Color::Red)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    f.render_widget(
        Paragraph::new(app.si_status.as_str()).style(status_style),
        chunks[5],
    );
}

fn stock_out_ui(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
        ])
        .split(area);

    let fields = [
        ("SKU", app.so_sku.as_str(), &app.so_focus, FormFocus::Sku),
        ("Quantity", app.so_qty.as_str(), &app.so_focus, FormFocus::Qty),
        (
            "Warehouse ID",
            app.so_wh.as_str(),
            &app.so_focus,
            FormFocus::Warehouse,
        ),
        (
            "Reference",
            app.so_ref.as_str(),
            &app.so_focus,
            FormFocus::Reference,
        ),
    ];

    for (i, (label, value, focus, expected)) in fields.iter().enumerate() {
        let style = if **focus == *expected {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        let block = Block::default()
            .title(format!(" {label} "))
            .borders(Borders::ALL)
            .style(style);
        f.render_widget(Paragraph::new(*value).block(block), chunks[i]);
    }

    let btn_style = if matches!(app.so_focus, FormFocus::Button) {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Red)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let btn = Paragraph::new("[ Stock Out ]")
        .block(Block::default().borders(Borders::ALL))
        .style(btn_style)
        .alignment(Alignment::Center);
    f.render_widget(btn, chunks[4]);

    let status_style = if app.so_status.starts_with("OK") {
        Style::default().fg(Color::Green)
    } else if app.so_status.starts_with("ERR") {
        Style::default().fg(Color::Red)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    f.render_widget(
        Paragraph::new(app.so_status.as_str()).style(status_style),
        chunks[5],
    );
}

fn check_ui(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([Constraint::Length(3), Constraint::Length(1), Constraint::Min(0)])
        .split(area);

    let block = Block::default()
        .title(" SKU ")
        .borders(Borders::ALL)
        .style(Style::default().fg(Color::Yellow));
    f.render_widget(
        Paragraph::new(app.ck_sku.as_str()).block(block),
        chunks[0],
    );

    let status_style = if app.ck_status.starts_with("ERR") {
        Style::default().fg(Color::Red)
    } else if !app.ck_status.is_empty() {
        Style::default().fg(Color::Green)
    } else {
        Style::default()
    };
    f.render_widget(
        Paragraph::new(app.ck_status.as_str()).style(status_style),
        chunks[1],
    );

    if app.ck_items.is_empty() {
        f.render_widget(
            Paragraph::new("Press Enter to check inventory")
                .style(Style::default().fg(Color::DarkGray))
                .alignment(Alignment::Center),
            chunks[2],
        );
        return;
    }

    let mut rows: Vec<Line> = Vec::new();
    for item in &app.ck_items {
        let name = display_name(item.product_name.as_deref(), item.variant_label.as_deref());
        let name = if name == "-" {
            "— nama belum dikenal katalog".to_string()
        } else {
            name
        };
        rows.push(Line::from(format!("  SKU     : {}", item.sku)));
        rows.push(Line::from(format!("  Product : {name}")));
        rows.push(Line::from(format!("  Lokasi  : {}", item.location)));
        rows.push(Line::from(Span::styled(
            format!("  Stock   : {} pcs", item.qty),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )));
        rows.push(Line::from(""));
    }
    f.render_widget(
        Paragraph::new(Text::from(rows))
            .block(Block::default().title(" Result ").borders(Borders::ALL)),
        chunks[2],
    );
}

fn transactions_ui(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);

    // Status line
    let status_style = if app.txn_status.starts_with("ERR") {
        Style::default().fg(Color::Red)
    } else if !app.txn_status.is_empty() {
        Style::default().fg(Color::Green)
    } else {
        Style::default()
    };
    f.render_widget(
        Paragraph::new(app.txn_status.as_str())
            .style(status_style),
        chunks[0],
    );

    if app.txn_rows.is_empty() {
        f.render_widget(
            Paragraph::new("Press Enter to load transactions")
                .style(Style::default().fg(Color::DarkGray))
                .alignment(Alignment::Center),
            chunks[1],
        );
        return;
    }

    // Build table rows
    let header_cells = ["Time", "SKU", "Product", "Delta", "Ref", "WH"]
        .iter()
        .map(|h| Cell::from(*h).style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)));
    let header = Row::new(header_cells).height(1).bottom_margin(1);

    let rows: Vec<Row> = app
        .txn_rows
        .iter()
        .map(|t| {
            let time = t.created_at.get(..19).unwrap_or(&t.created_at); // ISO -> YYYY-MM-DD HH:MM:SS
            let sku = t.sku.as_deref().unwrap_or("-");
            let product = display_name(t.product_name.as_deref(), t.variant_label.as_deref());
            let delta = &t.delta_qty;
            let ref_id = t.reference_id.as_deref().unwrap_or("-");
            let wh = t
                .location_to
                .as_deref()
                .or(t.location_from.as_deref())
                .map(String::from)
                .unwrap_or_else(|| t.warehouse_id.to_string());
            let delta_style = if delta.as_f64().unwrap_or(0.0) >= 0.0 {
                Style::default().fg(Color::Green)
            } else {
                Style::default().fg(Color::Red)
            };
            Row::new(vec![
                Cell::from(time),
                Cell::from(sku),
                Cell::from(product),
                Cell::from(delta.to_string()).style(delta_style),
                Cell::from(ref_id),
                Cell::from(wh),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(20),
            Constraint::Length(18),
            Constraint::Length(24),
            Constraint::Length(8),
            Constraint::Length(15),
            Constraint::Length(10),
        ],
    )
    .header(header)
    .block(Block::default().title(" Transactions ").borders(Borders::ALL))
    .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
    .highlight_symbol(">> ");

    f.render_stateful_widget(table, chunks[1], &mut ratatui::widgets::TableState::new().with_offset(app.txn_scroll));
}

fn categories_ui(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);

    // Status line
    let status_style = if app.cat_status.starts_with("ERR") {
        Style::default().fg(Color::Red)
    } else if !app.cat_status.is_empty() {
        Style::default().fg(Color::Green)
    } else {
        Style::default()
    };
    f.render_widget(Paragraph::new(app.cat_status.as_str()).style(status_style), chunks[0]);

    match app.cat_mode {
        CategoryMode::Browse => {
            if app.cat_rows.is_empty() {
                f.render_widget(
                    Paragraph::new("Press Enter or [5] to load categories\n\nn = new  |  Enter = edit  |  d = delete  |  ↑↓ = scroll")
                        .style(Style::default().fg(Color::DarkGray))
                        .alignment(Alignment::Center),
                    chunks[1],
                );
                return;
            }

            let header_cells = ["ID", "Name", "Slug"]
                .iter()
                .map(|h| Cell::from(*h).style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)));
            let header = Row::new(header_cells).height(1).bottom_margin(1);

            let rows: Vec<Row> = app.cat_rows.iter().map(|c| {
                Row::new(vec![
                    Cell::from(c.id.to_string()),
                    Cell::from(c.name.as_str()),
                    Cell::from(c.slug.as_str()),
                ])
            }).collect();

            let table = Table::new(
                rows,
                [
                    Constraint::Length(6),
                    Constraint::Length(20),
                    Constraint::Length(20),
                ],
            )
            .header(header)
            .block(Block::default().title(" Categories ").borders(Borders::ALL))
            .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
            .highlight_symbol(">> ");

            f.render_stateful_widget(
                table,
                chunks[1],
                &mut ratatui::widgets::TableState::new().with_offset(app.cat_scroll),
            );
        }
        CategoryMode::Create | CategoryMode::Edit(_) => {
            let is_edit = matches!(app.cat_mode, CategoryMode::Edit(_));

            let form_chunks = Layout::default()
                .direction(Direction::Vertical)
                .margin(1)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Length(3),
                    Constraint::Length(1),
                ])
                .split(chunks[1]);

            let name_block = Block::default()
                .title(" Name ")
                .borders(Borders::ALL)
                .style(Style::default().fg(Color::Yellow));
            f.render_widget(Paragraph::new(app.cat_name.as_str()).block(name_block), form_chunks[0]);

            let btn_style = Style::default()
                .fg(Color::Black)
                .bg(if is_edit { Color::Blue } else { Color::Green })
                .add_modifier(Modifier::BOLD);
            let btn = Paragraph::new(if is_edit { "[ Update ]" } else { "[ Create ]" })
                .block(Block::default().borders(Borders::ALL))
                .style(btn_style)
                .alignment(Alignment::Center);
            f.render_widget(btn, form_chunks[1]);

            f.render_widget(
                Paragraph::new("Enter: submit  |  Esc: back").style(Style::default().fg(Color::DarkGray)).alignment(Alignment::Center),
                form_chunks[2],
            );
        }
        CategoryMode::DeleteConfirm(_, ref name) => {
            let popup = centered_rect(40, 20, chunks[1]);
            f.render_widget(Clear, popup);

            let inner = Layout::default()
                .direction(Direction::Vertical)
                .margin(1)
                .constraints([Constraint::Min(0), Constraint::Length(3)])
                .split(popup);

            let msg = format!(" Delete category \"{name}\"?\n\n This will fail if products still reference it.");
            f.render_widget(
                Paragraph::new(msg.as_str())
                    .block(Block::default().title(" Confirm Delete ").borders(Borders::ALL))
                    .style(Style::default().fg(Color::Red))
                    .alignment(Alignment::Center),
                inner[0],
            );

            f.render_widget(
                Paragraph::new("Enter: confirm  |  Esc: cancel")
                    .style(Style::default().fg(Color::DarkGray))
                    .alignment(Alignment::Center),
                inner[1],
            );
        }
    }
}

fn warehouses_ui(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);

    let status_style = if app.wh_status.starts_with("ERR") {
        Style::default().fg(Color::Red)
    } else if !app.wh_status.is_empty() {
        Style::default().fg(Color::Green)
    } else {
        Style::default()
    };
    f.render_widget(Paragraph::new(app.wh_status.as_str()).style(status_style), chunks[0]);

    match app.wh_mode {
        WhMode::Browse => {
            if app.wh_rows.is_empty() {
                f.render_widget(
                    Paragraph::new("Press Enter or [6] to load warehouses\n\nn = new  |  Enter = edit  |  d = delete  |  ↑↓ = scroll\nTab = switch field")
                        .style(Style::default().fg(Color::DarkGray))
                        .alignment(Alignment::Center),
                    chunks[1],
                );
                return;
            }

            let header = Row::new(
                ["ID", "Name", "Location"]
                    .iter().map(|h| Cell::from(*h).style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)))
            ).height(1).bottom_margin(1);

            let rows: Vec<Row> = app.wh_rows.iter().map(|w| {
                Row::new(vec![
                    Cell::from(w.id.to_string()),
                    Cell::from(w.name.as_str()),
                    Cell::from(w.location.as_deref().unwrap_or("-")),
                ])
            }).collect();

            let table = Table::new(rows, [
                Constraint::Length(6),
                Constraint::Length(20),
                Constraint::Length(20),
            ])
            .header(header)
            .block(Block::default().title(" Warehouses ").borders(Borders::ALL))
            .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
            .highlight_symbol(">> ");

            f.render_stateful_widget(table, chunks[1],
                &mut ratatui::widgets::TableState::new().with_offset(app.wh_scroll));
        }
        WhMode::Create | WhMode::Edit(_) => {
            let is_edit = matches!(app.wh_mode, WhMode::Edit(_));

            let form_chunks = Layout::default()
                .direction(Direction::Vertical)
                .margin(1)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Length(3),
                    Constraint::Length(3),
                    Constraint::Length(1),
                ])
                .split(chunks[1]);

            let name_style = if matches!(app.wh_focus, WhFormFocus::Name) {
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            } else { Style::default() };
            f.render_widget(
                Paragraph::new(app.wh_name.as_str())
                    .block(Block::default().title(" Name ").borders(Borders::ALL).style(name_style)),
                form_chunks[0],
            );

            let loc_style = if matches!(app.wh_focus, WhFormFocus::Location) {
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            } else { Style::default() };
            f.render_widget(
                Paragraph::new(app.wh_location.as_str())
                    .block(Block::default().title(" Location ").borders(Borders::ALL).style(loc_style)),
                form_chunks[1],
            );

            let btn_style = Style::default().fg(Color::Black)
                .bg(if is_edit { Color::Blue } else { Color::Green })
                .add_modifier(Modifier::BOLD);
            f.render_widget(
                Paragraph::new(if is_edit { "[ Update ]" } else { "[ Create ]" })
                    .block(Block::default().borders(Borders::ALL))
                    .style(btn_style).alignment(Alignment::Center),
                form_chunks[2],
            );

            f.render_widget(
                Paragraph::new("Tab: next field  |  Enter: submit  |  Esc: back")
                    .style(Style::default().fg(Color::DarkGray)).alignment(Alignment::Center),
                form_chunks[3],
            );
        }
        WhMode::DeleteConfirm(_, ref name) => {
            let popup = centered_rect(40, 20, chunks[1]);
            f.render_widget(Clear, popup);

            let inner = Layout::default()
                .direction(Direction::Vertical)
                .margin(1)
                .constraints([Constraint::Min(0), Constraint::Length(3)])
                .split(popup);

            let msg = format!(" Delete warehouse \"{name}\"?\n\n This will fail if inventory/transactions still reference it.");
            f.render_widget(
                Paragraph::new(msg.as_str())
                    .block(Block::default().title(" Confirm Delete ").borders(Borders::ALL))
                    .style(Style::default().fg(Color::Red))
                    .alignment(Alignment::Center),
                inner[0],
            );
            f.render_widget(
                Paragraph::new("Enter: confirm  |  Esc: cancel")
                    .style(Style::default().fg(Color::DarkGray)).alignment(Alignment::Center),
                inner[1],
            );
        }
    }
}

fn products_ui(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([Constraint::Length(3), Constraint::Length(1), Constraint::Min(0)])
        .split(area);

    let search_block = Block::default()
        .title(" Search ")
        .borders(Borders::ALL)
        .style(Style::default().fg(Color::Yellow));
    f.render_widget(Paragraph::new(app.pr_search.as_str()).block(search_block), chunks[0]);

    let status_style = if app.pr_status.starts_with("ERR") {
        Style::default().fg(Color::Red)
    } else if !app.pr_status.is_empty() {
        Style::default().fg(Color::Green)
    } else {
        Style::default()
    };
    f.render_widget(Paragraph::new(app.pr_status.as_str()).style(status_style), chunks[1]);

    match app.pr_mode {
        PrMode::Browse => {
            if app.pr_rows.is_empty() && app.pr_status.is_empty() {
                f.render_widget(
                    Paragraph::new("Type search term and press Enter to find products\n\nn = new  |  e = edit  |  ↑↓ = scroll  |  Enter = detail  |  d = delete")
                        .style(Style::default().fg(Color::DarkGray)).alignment(Alignment::Center),
                    chunks[2],
                );
                return;
            }
            if app.pr_rows.is_empty() { return; }

            let header = Row::new(
                ["SKU", "Name", "Price", "Category", "Active"]
                    .iter().map(|h| Cell::from(*h).style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)))
            ).height(1).bottom_margin(1);

            let rows: Vec<Row> = app.pr_rows.iter().map(|p| {
                let active_style = if p.is_active {
                    Style::default().fg(Color::Green)
                } else { Style::default().fg(Color::DarkGray) };
                Row::new(vec![
                    Cell::from(p.sku.as_str()),
                    Cell::from(p.name.as_str()),
                    Cell::from(format!("{}", p.price)),
                    Cell::from(p.category_name.as_deref().unwrap_or("-")),
                    Cell::from(if p.is_active { "✓" } else { "✗" }).style(active_style),
                ])
            }).collect();

            let table = Table::new(rows, [
                Constraint::Length(15), Constraint::Length(20),
                Constraint::Length(10), Constraint::Length(15), Constraint::Length(8),
            ])
            .header(header)
            .block(Block::default().title(" Products ").borders(Borders::ALL))
            .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
            .highlight_symbol(">> ");

            f.render_stateful_widget(table, chunks[2],
                &mut ratatui::widgets::TableState::new().with_offset(app.pr_scroll));
        }
        PrMode::Detail => {
            if let Some(id) = app.pr_selected
                && let Some(p) = app.pr_rows.iter().find(|r| r.id == id)
            {
                let popup = centered_rect(50, 40, chunks[2]);
                f.render_widget(Clear, popup);
                let lines = vec![
                    Line::from(format!("  SKU        : {}", p.sku)),
                    Line::from(format!("  Name       : {}", p.name)),
                    Line::from(format!("  Price      : {}", p.price)),
                    Line::from("  Cost Price : (not loaded)"),
                    Line::from(format!("  Category   : {}", p.category_name.as_deref().unwrap_or("-"))),
                    Line::from(format!("  Active     : {}", if p.is_active { "Yes" } else { "No" })),
                    Line::from(""),
                    Line::from(Span::styled("  Esc to close", Style::default().fg(Color::DarkGray))),
                ];
                f.render_widget(
                    Paragraph::new(Text::from(lines))
                        .block(Block::default().title(" Product Detail ").borders(Borders::ALL))
                        .style(Style::default()),
                    popup,
                );
            }
        }
        PrMode::Create | PrMode::Edit(_) => {
            let is_edit = matches!(app.pr_mode, PrMode::Edit(_));

            let form_chunks = Layout::default()
                .direction(Direction::Vertical)
                .margin(1)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Length(3),
                    Constraint::Length(3),
                    Constraint::Length(3),
                    Constraint::Length(3),
                    Constraint::Length(3),
                    Constraint::Length(3),
                    Constraint::Length(1),
                ])
                .split(chunks[2]);

            let fields = [
                ("SKU", app.pr_form_sku.as_str(), &app.pr_form_focus, PrFormFocus::Sku),
                ("Name", app.pr_form_name.as_str(), &app.pr_form_focus, PrFormFocus::Name),
                ("Price", app.pr_form_price.as_str(), &app.pr_form_focus, PrFormFocus::Price),
                ("Cost Price", app.pr_form_cost.as_str(), &app.pr_form_focus, PrFormFocus::CostPrice),
                ("Category ID", app.pr_form_cat.as_str(), &app.pr_form_focus, PrFormFocus::CategoryId),
                ("Description", app.pr_form_desc.as_str(), &app.pr_form_focus, PrFormFocus::Desc),
            ];

            for (i, (label, value, focus, expected)) in fields.iter().enumerate() {
                let style = if **focus == *expected {
                    Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                f.render_widget(
                    Paragraph::new(*value)
                        .block(Block::default().title(format!(" {label} ")).borders(Borders::ALL).style(style)),
                    form_chunks[i],
                );
            }

            let btn_style = Style::default().fg(Color::Black)
                .bg(if is_edit { Color::Blue } else { Color::Green })
                .add_modifier(Modifier::BOLD);
            f.render_widget(
                Paragraph::new(if is_edit { "[ Update ]" } else { "[ Create ]" })
                    .block(Block::default().borders(Borders::ALL))
                    .style(btn_style).alignment(Alignment::Center),
                form_chunks[6],
            );

            f.render_widget(
                Paragraph::new("Tab: next field  |  Enter: submit  |  Esc: back")
                    .style(Style::default().fg(Color::DarkGray)).alignment(Alignment::Center),
                form_chunks[7],
            );
        }
        PrMode::DeleteConfirm(_, ref name) => {
            let popup = centered_rect(40, 20, chunks[2]);
            f.render_widget(Clear, popup);
            let inner = Layout::default()
                .direction(Direction::Vertical).margin(1)
                .constraints([Constraint::Min(0), Constraint::Length(3)])
                .split(popup);
            let msg = format!(" Delete product \"{name}\"?\n\n This will fail if inventory/transactions still reference it.");
            f.render_widget(
                Paragraph::new(msg.as_str())
                    .block(Block::default().title(" Confirm Delete ").borders(Borders::ALL))
                    .style(Style::default().fg(Color::Red)).alignment(Alignment::Center),
                inner[0],
            );
            f.render_widget(
                Paragraph::new("Enter: confirm  |  Esc: cancel")
                    .style(Style::default().fg(Color::DarkGray)).alignment(Alignment::Center),
                inner[1],
            );
        }
    }
}

fn adjustment_ui(f: &mut Frame, app: &App, area: Rect) {
    // Layar pendek (24 baris khas PC gudang): field satu baris teks
    // alih-alih kotak berbatas yang terjepit solver layout.
    let compact = area.height < 30;
    let field_h = if compact { 1 } else { 3 };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(field_h),
            Constraint::Min(if compact { 3 } else { 5 }),
            Constraint::Length(field_h),
            Constraint::Length(field_h),
            Constraint::Length(field_h),
            Constraint::Length(field_h),
            Constraint::Length(field_h),
            Constraint::Length(1),
        ])
        .split(area);

    let status_style = if app.adj_status.starts_with("ERR") {
        Style::default().fg(Color::Red)
    } else if !app.adj_status.is_empty() {
        Style::default().fg(Color::Green)
    } else {
        Style::default()
    };
    f.render_widget(
        Paragraph::new(app.adj_status.as_str()).style(status_style),
        chunks[0],
    );

    let search_style = if matches!(app.adj_focus, AdjFocus::Search) {
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    if compact {
        f.render_widget(
            Paragraph::new(format!(
                "Search SKU: {}  (ketik menyaring, ↑↓ pilih, Enter lanjut)",
                app.adj_search
            ))
            .style(search_style),
            chunks[1],
        );
    } else {
        f.render_widget(
            Paragraph::new(app.adj_search.as_str()).block(
                Block::default()
                    .title(" Search SKU — ketik untuk menyaring SKU dikenal ↑↓ pilih, Enter lanjut ")
                    .borders(Borders::ALL)
                    .style(search_style),
            ),
            chunks[1],
        );
    }

    let filtered = adj_filtered(app);
    let selected_pos = app.adj_selected_sku.as_ref().and_then(|sel| {
        filtered.iter().position(|r| &r.sku == sel)
    });
    if filtered.is_empty() {
        let hint = if app.adj_skus.is_empty() {
            "Daftar SKU dikenal kosong.\n\nBila salak belum terhubung katalog, ketik SKU manual di Search lalu Enter."
        } else {
            "Tidak ada SKU cocok dengan pencarian ini."
        };
        f.render_widget(
            Paragraph::new(hint)
                .style(Style::default().fg(Color::DarkGray))
                .alignment(Alignment::Center),
            chunks[2],
        );
    } else {
        let header = Row::new(
            ["SKU", "Produk (varian)"]
                .iter()
                .map(|h| Cell::from(*h).style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD))),
        )
        .height(1)
        .bottom_margin(1);
        let rows: Vec<Row> = filtered
            .iter()
            .map(|r| {
                Row::new(vec![
                    Cell::from(r.sku.as_str()),
                    Cell::from(display_name(
                        r.product_name.as_deref(),
                        r.variant_label.as_deref(),
                    )),
                ])
            })
            .collect();
        let table = Table::new(rows, [Constraint::Length(18), Constraint::Length(40)])
            .header(header)
            .block(Block::default().title(" SKU Dikenal (salak /known-skus) ").borders(Borders::ALL))
            .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
            .highlight_symbol(">> ");
        let offset = selected_pos.map(|p| p.saturating_sub(2)).unwrap_or(0);
        let mut state = ratatui::widgets::TableState::new().with_offset(offset);
        state.select(selected_pos);
        f.render_stateful_widget(table, chunks[2], &mut state);
    }

    let fields = [
        ("Delta (+/-)", app.adj_delta.as_str(), &app.adj_focus, AdjFocus::Delta),
        ("Lokasi / Warehouse", app.adj_location.as_str(), &app.adj_focus, AdjFocus::Location),
        ("Reference (opsional)", app.adj_reference.as_str(), &app.adj_focus, AdjFocus::Reference),
        ("Notes (opsional)", app.adj_notes.as_str(), &app.adj_focus, AdjFocus::Notes),
    ];
    for (i, (label, value, focus, expected)) in fields.iter().enumerate() {
        let style = if **focus == *expected {
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        if compact {
            f.render_widget(
                Paragraph::new(format!("{label}: {value}")).style(style),
                chunks[3 + i],
            );
        } else {
            f.render_widget(
                Paragraph::new(*value)
                    .block(Block::default().title(format!(" {label} ")).borders(Borders::ALL).style(style)),
                chunks[3 + i],
            );
        }
    }

    let btn_style = if matches!(app.adj_focus, AdjFocus::Button) {
        Style::default().fg(Color::Black).bg(Color::Green).add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let btn_label = match &app.adj_selected_sku {
        Some(sku) => format!("[ Adjust {sku} ]"),
        None => "[ Adjust ]".to_string(),
    };
    if compact {
        f.render_widget(
            Paragraph::new(btn_label).style(btn_style).alignment(Alignment::Center),
            chunks[7],
        );
    } else {
        f.render_widget(
            Paragraph::new(btn_label)
                .block(Block::default().borders(Borders::ALL))
                .style(btn_style)
                .alignment(Alignment::Center),
            chunks[7],
        );
    }

    f.render_widget(
        Paragraph::new("Tab: field berikutnya  |  Enter di Search: kunci SKU  |  Enter di tombol: kirim koreksi  |  Esc: mode pindah tab")
            .style(Style::default().fg(Color::DarkGray))
            .alignment(Alignment::Center),
        chunks[8],
    );
}

fn opname_ui(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(area);

    let loc_style = if matches!(app.op_mode, OpMode::Setup) {
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    f.render_widget(
        Paragraph::new(app.op_location.as_str()).block(
            Block::default()
                .title(" Lokasi Opname ")
                .borders(Borders::ALL)
                .style(loc_style),
        ),
        chunks[0],
    );

    let status_style = if app.op_status.starts_with("ERR") {
        Style::default().fg(Color::Red)
    } else if !app.op_status.is_empty() {
        Style::default().fg(Color::Green)
    } else {
        Style::default()
    };
    f.render_widget(
        Paragraph::new(app.op_status.as_str()).style(status_style),
        chunks[1],
    );

    match app.op_mode {
        OpMode::Confirm => {
            let (counted, changed, total_delta) = opname_variance(&app.op_rows);
            // Total taruh di atas: daftar baris bisa lebih panjang dari
            // layar (Paragraph tidak di-scroll), ringkasan harus tetap
            // terlihat sebelum staff menekan Enter.
            let mut lines: Vec<Line> = vec![
                Line::from(format!(
                    "  Opname {} @ {} — periksa varians sebelum kirim:",
                    app.op_opname_id,
                    app.op_location.trim()
                )),
                Line::from(format!(
                    "  Ringkasan: {counted} baris dihitung, {changed} baris berubah, total varians {total_delta:+} pcs."
                )),
                Line::from("  Baris yang qty fisiknya kosong tidak dikirim dan tidak diubah stoknya."),
                Line::from(""),
            ];
            for row in app
                .op_rows
                .iter()
                .filter(|r| r.qty_physical.trim().parse::<i64>().is_ok())
            {
                let physical: i64 = row.qty_physical.trim().parse().unwrap_or(0);
                let delta = physical.saturating_sub(row.qty_system);
                let delta_style = if delta > 0 {
                    Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)
                } else if delta < 0 {
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                lines.push(Line::from(vec![
                    Span::raw(format!(
                        "  {} — {}: sistem {} → fisik {}  (",
                        row.sku,
                        display_name(row.product_name.as_deref(), row.variant_label.as_deref()),
                        row.qty_system,
                        physical
                    )),
                    Span::styled(format!("{delta:+}"), delta_style),
                    Span::raw(")"),
                ]));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "  Enter = KIRIM opname ini  |  Esc = kembali hitung / perbaiki",
                Style::default().add_modifier(Modifier::BOLD),
            )));
            f.render_widget(
                Paragraph::new(Text::from(lines)).block(
                    Block::default()
                        .title(" Konfirmasi Varians Opname ")
                        .borders(Borders::ALL),
                ),
                chunks[2],
            );
        }
        _ => {
            if app.op_rows.is_empty() {
                f.render_widget(
                    Paragraph::new(
                        "1) Isi Lokasi lalu Enter — sheet semua SKU dikenal di lokasi itu dimuat dari salak (termasuk stok 0).\n\n2) ↑↓ pindah baris, ketik qty fisik hasil hitung.\n\n3) Enter — periksa ringkasan varians, baru kirim.",
                    )
                    .style(Style::default().fg(Color::DarkGray))
                    .alignment(Alignment::Center),
                    chunks[2],
                );
            } else {
                let header = Row::new(
                    ["SKU", "Produk (varian)", "Sistem", "Fisik", "Varians"]
                        .iter()
                        .map(|h| Cell::from(*h).style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD))),
                )
                .height(1)
                .bottom_margin(1);
                let selected = app.op_selected;
                let counting = matches!(app.op_mode, OpMode::Counting);
                let rows: Vec<Row> = app
                    .op_rows
                    .iter()
                    .enumerate()
                    .map(|(idx, r)| {
                        let physical = r.qty_physical.trim();
                        let (var_text, var_style) = match physical.parse::<i64>() {
                            Ok(p) => {
                                let d = p.saturating_sub(r.qty_system);
                                let style = if d > 0 {
                                    Style::default().fg(Color::Green)
                                } else if d < 0 {
                                    Style::default().fg(Color::Red)
                                } else {
                                    Style::default().fg(Color::DarkGray)
                                };
                                (format!("{d:+}"), style)
                            }
                            Err(_) => ("—".to_string(), Style::default().fg(Color::DarkGray)),
                        };
                        let physical_style = if counting && idx == selected {
                            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
                        } else {
                            Style::default()
                        };
                        Row::new(vec![
                            Cell::from(r.sku.as_str()),
                            Cell::from(display_name(
                                r.product_name.as_deref(),
                                r.variant_label.as_deref(),
                            )),
                            Cell::from(r.qty_system.to_string()),
                            Cell::from(if physical.is_empty() { "—".to_string() } else { physical.to_string() })
                                .style(physical_style),
                            Cell::from(var_text).style(var_style),
                        ])
                    })
                    .collect();
                let table = Table::new(
                    rows,
                    [
                        Constraint::Length(18),
                        Constraint::Length(32),
                        Constraint::Length(10),
                        Constraint::Length(10),
                        Constraint::Length(10),
                    ],
                )
                .header(header)
                .block(
                    Block::default()
                        .title(format!(" Sheet Opname @ {} ", app.op_location.trim()))
                        .borders(Borders::ALL),
                )
                .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
                .highlight_symbol(">> ");
                let offset = app.op_selected.saturating_sub(5);
                let mut state = ratatui::widgets::TableState::new().with_offset(offset);
                state.select(Some(app.op_selected.min(app.op_rows.len() - 1)));
                f.render_stateful_widget(table, chunks[2], &mut state);
            }
        }
    }

    let help = match app.op_mode {
        OpMode::Setup => "Enter: muat sheet lokasi  |  Tab: ke mode hitung (bila sheet sudah dimuat)  |  Esc: mode pindah tab",
        OpMode::Counting => "↑↓: pindah baris  |  ketik angka: qty fisik  |  Enter: ringkasan varians  |  Esc/Tab: kembali ke lokasi",
        OpMode::Confirm => "Enter: KIRIM opname  |  Esc: kembali hitung",
    };
    f.render_widget(
        Paragraph::new(help)
            .style(Style::default().fg(Color::DarkGray))
            .alignment(Alignment::Center),
        chunks[3],
    );
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op_row(sku: &str, qty_system: i64, qty_physical: &str) -> OpnameRow {
        OpnameRow {
            sku: sku.into(),
            product_name: None,
            variant_label: None,
            qty_system,
            qty_physical: qty_physical.into(),
        }
    }

    #[test]
    fn display_name_combines_product_and_variant() {
        assert_eq!(
            display_name(Some("Salad Buah"), Some("ukuran: besar")),
            "Salad Buah (ukuran: besar)"
        );
        assert_eq!(display_name(Some("Salad Buah"), None), "Salad Buah");
        assert_eq!(display_name(None, Some("ukuran: besar")), "ukuran: besar");
        assert_eq!(display_name(None, None), "-");
        assert_eq!(display_name(Some("  "), Some("")), "-");
    }

    #[test]
    fn human_error_translates_salak_details() {
        assert!(human_error(400, r#"{"detail":"Insufficient stock"}"#).contains("Stok tidak cukup"));
        assert!(human_error(404, r#"{"detail":"SKU not found"}"#).contains("tidak dikenal"));
        assert!(human_error(400, r#"{"detail":"delta must not be zero"}"#).contains("tidak boleh 0"));
        assert!(
            human_error(400, r#"{"detail":"unknown sku: abc-1"}"#)
                .contains("abc-1 tidak dikenal katalog")
        );
        assert!(
            human_error(400, r#"{"detail":"archived sku: abc-1"}"#).contains("diarsipkan")
        );
        assert!(human_error(500, r#"{"detail":"Internal server error"}"#).contains("500"));
        // Detail tak dikenal diteruskan apa adanya + status.
        assert_eq!(
            human_error(400, r#"{"detail":"sesuatu lain"}"#),
            "sesuatu lain (HTTP 400)"
        );
    }

    #[test]
    fn human_error_handles_empty_body_from_auth_middleware() {
        assert!(human_error(401, "").contains("401"));
        assert!(human_error(403, "").contains("403"));
        assert!(human_error(401, "bukan json").contains("401"));
    }

    #[test]
    fn validate_adjust_rejects_bad_input() {
        assert!(validate_adjust("", "5", "1").is_err());
        assert!(validate_adjust("abc-1", "0", "1").is_err());
        assert!(validate_adjust("abc-1", "banyak", "1").is_err());
        assert!(validate_adjust("abc-1", "5", "  ").is_err());
        assert_eq!(
            validate_adjust(" abc-1 ", "-2", " gudang-1 ").unwrap(),
            ("abc-1".to_string(), -2, "gudang-1".to_string())
        );
        assert_eq!(
            validate_adjust("abc-1", "+5", "1").unwrap().1,
            5
        );
    }

    #[test]
    fn build_opname_counts_skips_blank_rows_and_validates() {
        let rows = vec![
            op_row("a-1", 10, "12"),
            op_row("b-2", 3, ""),
            op_row("c-3", 0, "0"),
        ];
        assert_eq!(
            build_opname_counts(&rows).unwrap(),
            vec![("a-1".to_string(), 12), ("c-3".to_string(), 0)]
        );
        assert!(build_opname_counts(&[op_row("a-1", 1, "")]).is_err());
        assert!(build_opname_counts(&[op_row("a-1", 1, "-1")]).is_err());
        assert!(build_opname_counts(&[op_row("a-1", 1, "x")]).is_err());
    }

    #[test]
    fn opname_variance_summarizes_counted_changed_total() {
        let rows = vec![
            op_row("a-1", 10, "12"), // +2 berubah
            op_row("b-2", 3, "3"),   // 0 tidak berubah
            op_row("c-3", 5, ""),    // belum dihitung
            op_row("d-4", 5, "1"),   // -4 berubah
        ];
        assert_eq!(opname_variance(&rows), (3, 2, -2));
    }

    #[test]
    fn opname_id_format_is_unique_shaped_and_short() {
        let id = make_opname_id_at(1_700_000_000, 42, 1234);
        assert_eq!(id, "opname-1700000000-042-1234");
        assert!(id.len() <= 128);
        assert_ne!(new_opname_id(), "");
    }

    #[test]
    fn urlencoding_handles_space_and_utf8() {
        assert_eq!(urlencoding("gudang 1"), "gudang+1");
        assert_eq!(urlencoding("a-b_c.d"), "a-b_c.d");
        assert_eq!(urlencoding("é"), "%C3%A9");
    }
}
