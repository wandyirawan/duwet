# 🫐 Duwet — Warehouse TUI

Terminal-based warehouse management for Salad Buah ERP. Keyboard-driven, runs on potato PCs.

```
┌─ Duwet ───────────────────────────────────────────┐
| Stock In [0] | Stock Out [1] | Check [2] | Transactions [3] | Categories [4] | … | Adjustment [7] | Opname [8]
│────────────────────────────────────────────────────│
│ ┌─ SKU ────────┐  ┌─ Quantity ──┐  ┌─ Warehouse ┐ │
│ │ PRD-001      │  │ 10          │  │ 1          │ │
│ └──────────────┘  └─────────────┘  └────────────┘ │
│ ┌─ Reference ────────────────────────────────────┐ │
│ │ PO-2026-001                                    │ │
│ └────────────────────────────────────────────────┘ │
│              [ Stock In ]                          │
│ OK: +10 PRD-001                                    │
└────────────────────────────────────────────────────┘
```

## Stack

- **Rust** — Single binary, zero dependencies on target machine
- **Ratatui** — Terminal UI framework
- **Tokio** — Async runtime for HTTP calls
- **reqwest** — HTTP client to Salak + Mangosteen

## How It Works

```
Duwet TUI ──Login──→ Salak (:8000) POST /auth/login → Mangosteen
    │
    ├─ Stock In ──→ Salak (:8000) POST /stock-in
    ├─ Stock Out ─→ Salak (:8000) POST /stock-out
    ├─ Check ────→ Salak (:8000) GET /inventory?sku=X
    ├─ Transactions → Salak (:8000) GET /inventory/transactions
    ├─ Adjustment ─→ GET /known-skus, lalu POST /stock-adjust
    ├─ Opname ────→ GET /opname-sheet?location=X, lalu POST /opname
    └─ Categories ─→ Salak (:8000) GET/POST/PUT/DELETE /categories
```

## Quick Start

```bash
# Clone & build
git clone https://github.com/wandyirawan/duwet.git
cd duwet

# Configure
cp .env.example .env
# Edit: SALAK_URL, MANGOSTEEN_URL

# Run (dev)
make dev

# Build binary (for deployment)
make build
# → target/release/duwet
```

## Deployment to Warehouse PC

```bash
# Build on dev machine
make build

# Copy to warehouse PC (potato PC, no Rust needed)
scp target/release/duwet .env user@warehouse-pc:~/duwet/

# On warehouse PC
cd ~/duwet
# Edit .env to point to actual servers
./duwet
```

## Configuration

`.env`:

```env
SALAK_URL=http://192.168.1.10:8000
# Optional: skip the login screen with a pre-issued token (salak dev
# without IAM, or an externally managed session). Leave empty to log
# in through the TUI login screen instead.
# SALAK_TOKEN=
```

## Navigation

| Key | Action |
|-----|--------|
| `Tab` | Next field |
| `Shift+Tab` | Previous field |
| `Enter` | Submit / Fetch |
| `Esc` | Clear / Normal mode (in Adjustment/Opname: back one step; press again for tab-switch mode) |
| `1`-`9` | Switch tab (in Adjustment/Opname edit mode digits type into the form; `Esc` first to switch tabs) |
| `↑/↓` | Scroll table |
| `n` | New item (Categories) |
| `d` | Delete (Categories) |
| Type | Input text |

## Tabs

### Stock In (1)
- SKU, Quantity, Warehouse ID, Reference
- POST to Salak `/stock-in`

### Stock Out (2)
- SKU, Quantity, Warehouse ID, Reference
- POST to Salak `/stock-out`

### Check (3)
- SKU lookup
- GET Salak `/inventory?sku=X`
- Shows product name + variant label, location, and current stock per location

### Transactions (4)
- Read-only transaction history
- GET Salak `/inventory/transactions?limit=50`
- Table: Time | SKU | Product (name + variant) | Delta (color-coded) | Reference | Warehouse
- `↑/↓` to scroll, Enter to refresh

### Adjustment (8)
- Signed stock correction: pick a SKU from Salak's known SKUs (`GET /known-skus`)
  by typing to filter, `↑/↓` to choose, Enter to confirm; if the catalog cache
  is empty, type a SKU manually instead
- Fields: signed Delta (`5` adds, `-2` subtracts, `0` rejected), Location,
  optional Reference and Notes
- POST to Salak `/stock-adjust` (requires a login token with a mutating role
  when Salak runs with IAM)

### Opname (9)
- Opname-lite: type a location, Enter loads the sheet (`GET /opname-sheet`) —
  every known active SKU at that location, including zero stock
- `↑/↓` moves between rows, typing sets the physical count; rows left blank
  are not submitted and stay unchanged
- Enter shows a variance summary (system → physical, delta per row + totals)
  before anything is sent; Enter again submits one `POST /opname` with a fresh
  `opname_id` (safe to retry: Salak treats a replay as a duplicate)

### Categories (5)
- Full CRUD: Create, Read, Update, Delete via Salak `/categories`
- Table: ID | Name | Slug
- `n` → new, Enter → edit, `d` → delete with confirm dialog
- Slug auto-generated from name on backend

### Warehouses (6)
- Full CRUD via Salak `/warehouses`
- Table: ID | Name | Location
- `n` → new, Enter → edit, `d` → delete (409 if has inventory/transactions)
- Tab to cycle between Name & Location fields

## License

MIT

---

Part of **Salad Buah** — Pick the fruits you need. Skip the rest.
