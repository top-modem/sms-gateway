# 小牛智卡 eSIM 操作流程说明

本文说明如何通过 HTTP API 操作 eSIM 芯片（eUICC），包括：下载、启用、停用、删除 Profile，处理通知，一键开通和批量操作。

配套 Postman 集合：`doc/postman/sms-gateway-esim.postman_collection.json`。总集合 `doc/postman/sms-gateway.postman_collection.json` 的 “08. eSIM” 文件夹里也有同样的请求。

---

## 1. 前置条件

1. 机器支持 eSIM（端口列表中 `esim_capable = true`）。
2. 已安装 [lpac](https://github.com/estkme-group/lpac)，读卡器驱动正常（PC/SC）。
3. 在 `config.toml` 的 `[settings]` 中开启 eSIM：

```toml
esim_enabled = true                  # 总开关，关闭时所有 eSIM 接口返回 403
lpac_exe = "lpac"                    # lpac 路径
lpac_apdu_backend = "pcsc"
lpac_http_backend = "winhttp"
# esim_default_smdp = ""             # 下载时未提供 smdp 则使用此地址
# esim_reader_settle_ms = 1500       # 切换到 eSIM 模式后等待读卡器出现的时间（毫秒）
# esim_source_dir = "./esim/com_port" # 批量激活码来源目录
# esim_batch_auto_enable = true      # 批量下载后自动启用
# esim_batch_replace_existing = true # 批量下载前删除端口上已有 Profile
# esim_batch_stop_on_error = false   # 某端口失败时是否中止剩余端口
```

4. 所有接口都使用 Basic Auth（`config.toml` 中的 `username` / `password`）。基础地址为 `http://<server_host>:<server_port>`，例如 `http://127.0.0.1:8080`。

---

## 2. 基本概念

| 概念 | 说明 |
|------|------|
| 端口 `{com}` | 模块串口名，如 `COM2`。所有单端口接口都写在路径中：`/api/esim/COM2/...` |
| 会话 (session) | 操作 eUICC 前，端口必须切换到 eSIM 模式（`session/enter`），操作完成后切回正常模式（`session/exit`）。**全机同一时间只能有一个端口处于会话中**。 |
| Profile | eSIM 中的一张“虚拟卡”，用 ICCID 标识。**每张芯片最多 20 个 Profile，同一时间只能启用 1 个**。 |
| 激活码 | `LPA:1$<SM-DP+ 地址>$<Matching ID>[$<确认码>]`，通常来自运营商二维码。 |
| 通知 (notification) | 下载/启用/停用/删除后 eUICC 产生的 GSMA 通知，需要 `process` 上报给运营商 SM-DP+。 |

### 2.1 统一返回格式

成功：

```json
{ "success": true, "data": { ... } }
```

失败：

```json
{ "success": false, "error": "port COM2 is not in an eSIM session", "code": null }
```

| HTTP 状态 | 含义 | 处理建议 |
|-----------|------|----------|
| 400 | 端口不支持 eSIM，或请求无效（如已满 20 个 Profile、未指定 ICCID） | 检查参数 |
| 401 | 认证失败 | 检查用户名密码 |
| 403 | eSIM 功能未开启 (`esim_enabled = false`) | 修改配置并重启 |
| 404 | 端口不存在 | 检查 `{com}` |
| 409 | 会话被其他端口占用 / 当前端口未进入会话 / 批量任务正在运行 | 先 `exit` 其他端口，或先 `enter` 本端口 |
| 500 | AT 指令失败，或无法运行 lpac | 执行 `reset` 后重试；检查 lpac 路径 |
| 502 | lpac 返回错误，`code` 为 lpac 错误码 | 查看 `error`，常见为激活码错误、网络不通、Profile 已被使用 |

---

## 3. 流程总览

```mermaid
flowchart TD
    A[GET /esim/ports<br/>确认 esim_capable] --> B{选择方式}
    B -->|单端口 推荐| P[POST /esim/COM/provision<br/>一键开通]
    B -->|单端口 手动| E[POST session/enter]
    B -->|多端口| BT[POST /esim/batch]
    E --> C[GET chip / GET profiles]
    C --> D[POST profiles/download]
    D --> EN[POST profiles/enable]
    EN --> N[GET notifications<br/>POST notifications/process]
    N --> X[POST session/exit]
    BT --> S[GET /esim/batch 或 SSE /esim/batch/events]
    X --> V[GET /esim/ports / GET /sims/info<br/>确认新 ICCID 已注册]
    P --> V
    S --> V
    E -.出错/卡死.-> R[POST /esim/COM/reset]
```

---

## 4. 查询类接口（无需会话）

### 4.1 列出端口

`GET /api/esim/ports`

```json
{
  "success": true,
  "data": [
    {
      "com_port": "COM2",
      "machine_type": "...",
      "esim_capable": true,
      "esim_mode": false,
      "session_active": false,
      "sim_id": "8944...",
      "eid": "8904...",
      "profile_count": 2,
      "active_iccid": "8944...",
      "active_name": "UK-01",
      "profiles_refreshed_at": "2026-08-25 10:00:00",
      "last_op": "download",
      "last_status": "ok",
      "last_message": "ok",
      "last_at": "2026-08-25 10:00:00"
    }
  ]
}
```

- `esim_capable`：只有为 `true` 的端口才能操作。
- `session_active`：该端口正占用 eSIM 会话。

### 4.2 缓存的 Profile 清单

`GET /api/esim/{com}/inventory`：读取数据库缓存，不切换模块模式，适合页面展示。

`POST /api/esim/{com}/inventory/refresh`：自动 enter → 读 EID 和 Profile → exit，并更新缓存。

```json
{
  "success": true,
  "data": {
    "com_port": "COM2",
    "eid": "8904...",
    "profiles_refreshed_at": "2026-08-25 10:00:00",
    "max_profiles": 20,
    "session_active": false,
    "profiles": [
      {
        "iccid": "8944...",
        "state": "enabled",
        "nickname": "UK-01",
        "profile_name": "...",
        "service_provider_name": "...",
        "display_name": "UK-01",
        "phone_number": "447700000001"
      }
    ]
  }
}
```

---

## 5. 方式一：一键开通（推荐）

`POST /api/esim/{com}/provision`

```json
{
  "activation_code": "LPA:1$smdp.example.com$MATCHING-ID",
  "phone_number": "447700000001"
}
```

服务端自动执行：进入会话 → 下载 → 启用 → 处理全部通知 → 退出会话。**无论成功或失败都会退出会话。**

返回：

```json
{
  "success": true,
  "data": {
    "iccid": "8944...",
    "enabled": true,
    "enable_error": null,
    "result": { }
  }
}
```

- `enabled = false` 且 `enable_error` 有值：Profile 已下载，但启用失败。可以用手动流程再启用一次。
- `phone_number` 可选，会按 ICCID 保存到 SIM 卡号码表。

---

## 6. 方式二：手动逐步操作

适合需要查看中间结果或排查问题的场景。**任何一步出错，都必须执行第 8 步退出（或第 9 节的 reset），否则其他端口无法进入会话。**

### 第 1 步：进入会话

`POST /api/esim/{com}/session/enter`

```json
{ "success": true, "data": { "com_port": "COM2", "esim_mode": true } }
```

如果其他端口正在会话中，会返回 `409 eSIM session busy on COM5`。

### 第 2 步：读取芯片信息（EID、剩余空间）

`GET /api/esim/{com}/chip`

### 第 3 步：列出 Profile

`GET /api/esim/{com}/profiles`

返回格式与 4.2 相同。确认 Profile 数量少于 20 个。

### 第 4 步：下载 Profile

`POST /api/esim/{com}/profiles/download`

写法 A，使用完整激活码：

```json
{
  "activation_code": "LPA:1$smdp.example.com$MATCHING-ID",
  "confirmation_code": null,
  "phone_number": "447700000001",
  "enable": true
}
```

写法 B，分开填写：

```json
{
  "smdp": "smdp.example.com",
  "matching_id": "MATCHING-ID",
  "confirmation_code": null,
  "imei": null,
  "phone_number": "447700000001",
  "enable": true
}
```

| 字段 | 必填 | 说明 |
|------|------|------|
| `activation_code` | 二选一 | 完整 LPA 激活码 |
| `smdp` + `matching_id` | 二选一 | `smdp` 为空时使用 `esim_default_smdp` |
| `confirmation_code` | 否 | 运营商要求的确认码 |
| `imei` | 否 | 上报给 SM-DP+ 的 IMEI |
| `phone_number` | 否 | 该 Profile 的号码，按 ICCID 保存 |
| `enable` | 否 | `true` 时下载后立即启用（默认 `false`） |

返回：`{ "iccid": "...", "enabled": true, "enable_error": null, "result": {...} }`

下载可能需要 30 秒到数分钟，请把 HTTP 客户端的超时设置得长一些。

### 第 5 步：启用 Profile（第 4 步已 `enable: true` 可跳过）

`POST /api/esim/{com}/profiles/enable`

```json
{ "iccid": "8944...", "refresh_flag": true }
```

只能有一个 Profile 处于启用状态。服务端会自动停用当前启用的 Profile，然后再启用目标。

### 第 6 步：查看通知

`GET /api/esim/{com}/notifications`

```json
{ "success": true, "data": [ { "seqNumber": 1, "profileManagementOperation": "install", "notificationAddress": "smdp.example.com", "iccid": "8944..." } ] }
```

### 第 7 步：处理通知

`POST /api/esim/{com}/notifications/process`

```json
{ "seq": "1", "remove": true }
```

逐条处理。`remove: true` 表示上报成功后从芯片删除该通知。

如果只想删除通知、不上报，可调用 `POST /api/esim/{com}/notifications/remove?seq=1`。

### 第 8 步：退出会话（必须）

`POST /api/esim/{com}/session/exit`

```json
{ "success": true, "data": { "com_port": "COM2", "esim_mode": false } }
```

退出后模块切回正常模式，并用新启用的 Profile 注册网络。随后可用 `GET /api/esim/ports` 或 `GET /api/sims/info` 确认新 ICCID 已上线。上线后就可以用这张卡收发短信和彩信（见《API使用说明书》）。

---

## 7. Profile 管理（启用 / 停用 / 删除 / 昵称）

以下接口都要求端口**已进入会话**，否则返回 `409 not in an eSIM session`。

| 操作 | 接口 | 请求体 |
|------|------|--------|
| 启用 | `POST /api/esim/{com}/profiles/enable` | `{ "iccid": "...", "refresh_flag": true }` |
| 停用 | `POST /api/esim/{com}/profiles/disable` | `{ "iccid": "...", "refresh_flag": true }` |
| 删除 | `POST /api/esim/{com}/profiles/delete` | `{ "iccid": "..." }` |
| 昵称 | `POST /api/esim/{com}/profiles/nickname` | `{ "iccid": "...", "nickname": "UK-01" }` |

标准顺序：

1. `POST session/enter`
2. 调用上表中的操作，可以连续执行多个。
3. `GET notifications`，然后逐条 `POST notifications/process`。
4. `POST session/exit`

注意：

- 删除已启用的 Profile 时，会先自动停用再删除。**删除不可恢复**，激活码通常也不能再次使用。
- 部分 lpac 版本在实际已成功时仍会报错。服务端会回读 Profile 列表进行确认，此时返回结果中带有 `"normalized": true`。

### 7.1 绑定号码（无需会话）

`PUT /api/esim/msisdn/{iccid}`

```json
{ "phone_number": "447700000001" }
```

该接口把号码按 ICCID 保存到 SIM 卡表，`phone_number` 传 `null` 可清除。

---

## 8. 批量操作（多端口）

批量任务在后台按端口**依次执行**。每个端口都会自动 enter → 操作 → exit，无需手动管理会话。

启动条件：没有端口处于手动会话中，并且没有其他批量任务在运行，否则返回 409。

### 8.1 启动

`POST /api/esim/batch`

```json
{
  "op": "download",
  "auto_enable": true,
  "replace_existing": false,
  "stop_on_error": false,
  "all_profiles": false,
  "items": [
    { "com_port": "COM2", "activation_code": "LPA:1$smdp.example.com$ID-1", "phone_number": "447700000001" },
    { "com_port": "COM3", "smdp": "smdp.example.com", "matching_id": "ID-2" }
  ]
}
```

| `op` | 作用 | `items[]` 需要的字段 |
|------|------|----------------------|
| `download` | 下载（并按 `auto_enable` 启用）Profile，然后处理通知 | `activation_code`，或 `smdp` + `matching_id`。缺少时该端口为 `skipped` |
| `activate` | 启用 | `iccid`。不传时，端口上只有 1 个 Profile 才会自动选中 |
| `deactivate` | 停用 | `iccid`。不传时停用当前启用的 Profile |
| `delete` | 删除 | `iccid`。不传时需设置 `all_profiles: true`，删除端口上全部 Profile |
| `refresh` | 刷新 EID 与 Profile 缓存 | 只需 `com_port` |

可选参数（不传时使用 `config.toml` 中的默认值）：

- `auto_enable`：下载后启用。
- `replace_existing`：下载前删除端口上已有的全部 Profile（适合单 Profile 卡）。
- `stop_on_error`：某端口失败后，剩余端口全部标记为 `skipped`。

返回：`{ "success": true, "data": { "job_id": "..." } }`

### 8.2 查看进度

轮询：`GET /api/esim/batch`

```json
{
  "success": true,
  "data": {
    "id": "...",
    "op": "download",
    "status": "running",
    "items": [
      { "com_port": "COM2", "status": "ok", "message": "ok", "iccid": "8944..." },
      { "com_port": "COM3", "status": "running", "message": null, "iccid": null }
    ],
    "started_at": "2026-08-25T10:00:00+00:00",
    "finished_at": null
  }
}
```

- 任务 `status`：`running` | `done` | `cancelled`
- 端口 `status`：`pending` | `running` | `ok` | `failed` | `skipped`

也可以通过 SSE 实时接收进度：`GET /api/esim/batch/events`（事件名 `batch`，每次变化推送完整快照）。

### 8.3 取消

`POST /api/esim/batch/cancel`：正在执行的端口会做完，剩余端口标记为 `skipped`，任务状态变为 `cancelled`。

### 8.4 激活码来源

- `GET /api/esim/sources`：扫描 `esim_source_dir`（默认 `./esim/com_port`）中的二维码图片和文本文件。
  - 文件名是数字时自动对应端口（`2.jpg` → `COM2`，返回字段 `port_hint`）。
  - 文本文件每行可写 `LPA:1$...$...` 加号码。
- `POST /api/esim/sources/upload`：以 `multipart/form-data` 上传二维码图片或文本文件，只解析、不保存。

返回的每个激活码：

```json
{ "raw_lpa": "LPA:1$smdp.example.com$ID-1", "smdp": "smdp.example.com", "matching_id": "ID-1", "confirmation_code": null, "source": "qr:2.jpg", "port_hint": 2, "label": "447700000001" }
```

把 `raw_lpa` 填入批量请求的 `activation_code`，`label`（号码）填入 `phone_number` 即可。

---

## 9. 异常恢复

| 现象 | 处理 |
|------|------|
| `enter` 返回 409 busy | 先对占用端口执行 `session/exit`。如果仍失败，执行 `POST /api/esim/{占用端口}/reset` |
| `exit` 失败、模块停在 eSIM 模式、端口一直无信号 | `POST /api/esim/{com}/reset`（ath0 恢复出厂模式并释放会话） |
| 下载返回 502 | 查看 `error`：激活码已被使用或错误、SM-DP+ 不可达、确认码错误等，与运营商核对 |
| 下载返回 400 “already holds 20 profiles” | 先删除不用的 Profile |
| 读卡器未就绪（lpac 报 reader / pcsc 错误） | 增大 `esim_reader_settle_ms`，然后重新 enter |
| 新 Profile 启用后没有网络 | 确认已 `exit`，等待模块重新注册。必要时调用 `POST /api/sims/restart-ports` 重启该端口 |

服务端在 `enter` 失败时，会自动执行一次 ath0 并重试。

---

## 10. curl 示例

```bash
BASE=http://127.0.0.1:8080
AUTH=admin:123456

# 一键开通
curl -u $AUTH -X POST $BASE/api/esim/COM2/provision \
  -H "Content-Type: application/json" \
  -d '{"activation_code":"LPA:1$smdp.example.com$MATCHING-ID","phone_number":"447700000001"}'

# 手动：进入 → 列表 → 启用 → 退出
curl -u $AUTH -X POST $BASE/api/esim/COM2/session/enter
curl -u $AUTH $BASE/api/esim/COM2/profiles
curl -u $AUTH -X POST $BASE/api/esim/COM2/profiles/enable \
  -H "Content-Type: application/json" -d '{"iccid":"8944xxxxxxxxxxxxxxxx"}'
curl -u $AUTH -X POST $BASE/api/esim/COM2/session/exit

# 批量刷新
curl -u $AUTH -X POST $BASE/api/esim/batch -H "Content-Type: application/json" \
  -d '{"op":"refresh","items":[{"com_port":"COM2"},{"com_port":"COM3"}]}'
curl -u $AUTH $BASE/api/esim/batch
```

---

## 11. Postman 使用

1. 导入 `doc/postman/sms-gateway-esim.postman_collection.json`。
2. 在集合变量中修改 `baseUrl`、`username`、`password`、`com`、`activation_code`、`esim_phone`。
3. 按文件夹顺序执行：
   - “0. 准备 / 查询”
   - “2. 一键开通”，或“1. 手动流程”中的 Step1 → Step8
   - 多端口使用“4. 批量操作”
4. 以下变量会由请求的测试脚本自动回填，无需手动复制：
   - `iccid`：下载或列出 Profile 后回填。
   - `seq`：列出通知后回填。
   - `job_id`：启动批量任务后回填。
