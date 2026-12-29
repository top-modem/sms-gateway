# 小牛智卡 SMS Gateway HTTP API 使用说明书

本文档列出 SMS Gateway 的全部 REST API，包括请求和响应格式、认证方式和常用示例。配套的 Postman 集合可以直接导入（见第 5 节）。

常用功能速查：

| 功能 | 接口 |
|------|------|
| 发送短信 | `POST /api/sms` |
| 接收短信 | `GET /api/sms?direction=inbox`、SSE `GET /api/sms/sse`、Webhook 推送（3.2.2） |
| 删除短信 | `DELETE /api/sms/{id}`、`DELETE /api/sms?sim_id=` |
| 发送彩信 | `POST /api/mms`，然后用 `GET /api/mms/{id}` 查询状态 |
| 接收彩信 | `GET /api/mms/inbox`、`GET /api/mms/inbox/{id}`、`GET /api/mms/inbox/{id}/parts/{part_id}` |
| 删除彩信 | `DELETE /api/mms/{id}`、`DELETE /api/mms/inbox/{id}`、按 SIM 批量删除 |
| eSIM 操作 | 见 3.10 与独立文档 [ESIM操作流程.md](ESIM操作流程.md) |

---

## 1. 概述

- **框架**: Rust + Axum 0.8
- **基础地址**: `http://<server_host>:<server_port>`，默认 `http://127.0.0.1:8080`
- **API 根路径**: 所有接口均挂载在 `/api` 下
- **前端静态资源**: 非 `/api` 路径会返回 `frontend/dist` 中的 SPA 资源
- **认证方式**: 所有 `/api` 接口均使用 **Basic Auth**；用户名/密码读取自 `config.toml`
  - 默认用户名: `admin`
  - 默认密码: `123456`
  - HTTP 请求头: `Authorization: Basic <base64(username:password)>`，例如 `Basic YWRtaW46MTIzNDU2`

---

## 2. 通用约定

### 2.1 状态码

| 状态码 | 含义 |
|--------|------|
| 200    | 成功 |
| 202    | 已接受（异步任务） |
| 204    | 成功但无返回内容（如 `/api/check`） |
| 400    | 请求参数错误 |
| 401    | 未认证 / Basic Auth 失败 |
| 403    | 功能未开启（如 eSIM 未启用） |
| 404    | 资源不存在 |
| 409    | 状态冲突（如彩信正在发送/下载中、eSIM 会话被占用） |
| 500    | 服务器内部错误 |
| 502    | 调制解调器（Modem）或 lpac 操作失败 |

### 2.1.1 ID 说明

| 名称 | 说明 |
|------|------|
| `sim_id` | SIM 卡 ICCID，用来标识收发所用的卡，可从 `GET /api/sim-cards` 或 `GET /api/sims/info` 获取 |
| `phone_number` | SIM 卡自身的号码（需已录入），可代替 `sim_id` 使用 |
| `contact_id` | 对方号码 |
| `com_port` / `com` | 串口名，如 `COM2` |

### 2.2 通用数据类型

| 类型 | 说明 |
|------|------|
| `SmsStatus` | `0=未读`, `1=已读`, `2=发送中`, `3=失败` |
| `SmsStorage` | `"SIM"`, `"ME"`, `"MT"` |
| `PhoneResultStatus` | `"Success"`, `"Skipped"`, `"Failed"` |

---

## 3. 接口分组

### 3.1 健康检查与服务控制

#### GET `/api/check`
验证 Basic Auth 是否有效，无返回体。

**响应**: `204 No Content`

---

#### GET `/api/update/status` / POST `/api/update/check`
查询自动更新状态 / 立即检查更新。

---

#### GET `/api/service/status`
获取服务运行状态。

**响应**:
```json
{ "running": true }
```

---

#### POST `/api/service/start`
启动内部服务运行标志。

**响应**:
```json
{ "running": true }
```

---

#### POST `/api/service/stop`
停止内部服务运行标志。

**响应**:
```json
{ "running": false }
```

---

### 3.2 SMS 短信

#### 3.2.1 发送短信

见下方 `POST /api/sms`。发送是同步的，接口返回时短信已经交给模块。

#### 3.2.2 接收短信的方式

模块收到短信后，网关会自动读取并写入数据库，无需调用接口触发。外部系统可以通过以下任一方式获取：

1. **轮询**：`GET /api/sms?direction=inbox&page=1&per_page=20`，可加 `sim_id` 只看某张卡。按时间倒序返回。
2. **只取未读**：`POST /api/conversations/{contact_id}/unread` 返回该号码发来的未读短信，并将其标记为已读。
3. **实时推送 (SSE)**：`GET /api/sms/sse`，事件名 `conversations`。
4. **Webhook 主动推送**：在 `config.toml` 中配置，网关收到短信后会 POST 到你的地址：

```toml
[[settings.webhooks]]
url = "https://your-server/sms"
method = "POST"
include_self_sent = false          # 是否连同发出的短信一起推送
[settings.webhooks.headers]
"Content-Type" = "application/json"
# 占位符: @contact@ 对方号码, @message@ 内容, @timestamp@ 时间, @sim@ sim_id, @send@ 是否为发出
body = '''{"from":"@contact@","message":"@message@","timestamp":"@timestamp@","sim_id":"@sim@","is_outgoing":@send@}'''
```

5. **立即读取**：`GET /api/sims/{sim_id}/refresh` 立刻从模块读一次短信（一般不需要）。

#### 3.2.3 删除短信

见下方 `DELETE /api/sms/{id}` 与 `DELETE /api/sms`。删除只针对网关数据库；模块和 SIM 中的短信在读取后已自动清除。

---

#### GET `/api/sms`
分页查询短信记录。

**查询参数**:
| 参数 | 类型 | 必填 | 说明 |
|------|------|------|------|
| page | u32 | **是** | 页码，从 1 开始 |
| per_page | u32 | **是** | 每页条数 |
| direction | String | 否 | `inbox`（接收）或 `sent`（发出） |
| sim_id | String | 否 | 只看某张 SIM（与 `direction` 或 `contact_id` 一起使用） |
| contact_id | String | 否 | 与某号码的往来短信 |

**响应示例**:
```json
{
  "data": [
    {
      "id": 1,
      "contact_id": "+8618126101015",
      "timestamp": "2026-07-16T08:30:00",
      "message": "hello",
      "sim_id": "8901234567890123456",
      "send": true,
      "status": 1,
      "uploaded_to_platform": false,
      "platform_item_id": null,
      "platform_uploaded_at": null,
      "platform_response": null
    }
  ],
  "total": 100,
  "page": 1,
  "per_page": 20
}
```

当传入 `direction` 时，`data` 中每一项额外包含 `contact_name`（不含平台上传字段）。

字段说明：`send=false` 为接收、`true` 为发出；`status` 0 未读 / 1 已读 / 2 发送中 / 3 失败。

---

#### POST `/api/sms`
发送短信。`sim_id` 与 `phone_number` 至少提供一个。

**请求体**:
```json
{
  "sim_id": "8901234567890123456",
  "phone_number": "+8618126101015",
  "contact": { "id": "+8618126101015", "name": "Test" },
  "message": "hello from postman",
  "new": true
}
```

**响应成功**:
```json
{ "sms_id": 123, "contact_id": "+8618126101015" }
```

| 字段 | 必填 | 说明 |
|------|------|------|
| `sim_id` | 二选一 | 发送卡的 ICCID |
| `phone_number` | 二选一 | 发送卡自身号码（需已录入），用于查找 `sim_id` |
| `contact.id` | 是 | 对方号码 |
| `contact.name` | 是 | 联系人名称（可与号码相同） |
| `message` | 是 | 短信内容，长短信自动分段 |
| `new` | 是 | `true` 时自动创建联系人 |

**错误**:
- 400: 未提供 `sim_id` 或 `phone_number`
- 404: 找不到 SIM
- 500: 发送失败

---

#### GET `/api/sms/sse`
短信/会话实时 Server-Sent Events 流。

**请求头**: `Accept: text/event-stream`

**事件类型**: `conversations`，数据为会话数组，每项包含 `contact {id, name}` 和 `sms_preview {message, timestamp, status, sim_id}`。另有每 15 秒一次的 `keep-alive`。

---

#### DELETE `/api/sms/{id}`
删除单条短信。

**查询参数（可选）**: `sim_id` 或 `phone_number`。传入时，只有短信属于该卡才会删除，防止误删。

**响应**:
```json
{ "deleted": true, "id": 123 }
```
不存在或不属于该卡时返回 `404`。

---

#### DELETE `/api/sms`
删除某张卡的全部短信（包括收到的和发出的）。

**查询参数**: `sim_id` 与 `phone_number` **必须且只能传一个**，否则返回 `400`。

**响应**:
```json
{ "deleted": true, "deleted_count": 42, "sim_id": "8944...", "phone_number": null }
```

---

### 3.3 SIM 与 AT 指令

#### GET `/api/sims/info`
获取所有调制解调器（SIM）的运行时信息，包括信号、网络、运营商、型号等。

**响应**: 调制解调器对象数组。

---

#### POST `/api/sims/force-register` / `/api/sims/re-register`
让指定 SIM 立即重新注册网络。

**请求体**:
```json
{ "sim_ids": ["8944..."] }
```

**响应**: `{ "results": [{ "sim_id": "...", "com_port": "COM2", "success": true, "message": "..." }] }`

---

#### POST `/api/sims/restart-ports` / GET `/api/sims/restart-status`
重启指定端口的模块，并查询重启进度。

**请求体**:
```json
{ "com_ports": ["COM2", "COM3"] }
```

---

#### GET `/api/sims/{sim_id}/refresh`
从指定 SIM 读取未读短信并写入数据库。

**响应**: `200` 空体；失败返回 `502` 及错误文本。

---

#### POST `/api/at/{com_port}`
向指定串口发送原始 AT 指令。

**请求体**:
```json
{ "command": "AT+CSQ" }
```

**响应成功**:
```json
{ "response": "+CSQ: 20,0\r\n\r\nOK\r\n" }
```

**响应失败**:
```json
{ "error": "Modem not found on port: COM99" }
```

---

#### GET `/api/sim-cards`
获取数据库中所有 SIM 卡记录。

**响应**: `[SimCard]`

```json
[
  {
    "id": "8901234567890123456",
    "imsi": "460001234567890",
    "phone_number": "+8618126101015",
    "alias": "Office SIM",
    "country_code": "CN",
    "created_at": "2026-01-01T00:00:00",
    "updated_at": "2026-07-16T08:00:00"
  }
]
```

---

#### GET `/api/sims/stats`
按 SIM 统计收发短信数量。

**响应**:
```json
[
  { "sim_id": "8901...", "recv": 10, "sent": 5, "phone_number": "+8618126101015" }
]
```

---

#### GET `/api/sims/{sim_id}/info`
获取指定 SIM 的增强信息。

---

#### PUT `/api/sim-cards/{sim_id}/alias`
修改 SIM 卡别名。

**请求体**:
```json
{ "alias": "Office SIM" }
```

---

#### PUT `/api/sim-cards/{sim_id}/phone`
仅修改数据库中 SIM 卡手机号（不写入 SIM）。

**请求体**:
```json
{ "phone_number": "+8618126101015" }
```

---

#### POST `/api/sims/{sim_id}/phone`
通过 AT 指令将手机号写入 SIM 并持久化到数据库。

**请求体**:
```json
{ "phone_number": "+8618126101015" }
```

---

#### GET `/api/sims/{sim_id}/storage`
获取 SIM 短信存储状态。

**响应**:
```json
{ "status": "SIM: 5/50, ME: 0/100" }
```

---

#### PUT `/api/sims/{sim_id}/storage`
设置 SIM 短信存储位置。

**请求体**:
```json
{ "storage": "SIM" }
```

可选值: `"SIM"`, `"ME"`, `"MT"`。

---

### 3.4 联系人与会话

#### GET `/api/contacts`
获取所有联系人。

**响应**:
```json
[
  { "id": "+8618126101015", "name": "Test" }
]
```

---

#### POST `/api/contacts`
创建联系人。

**请求体**:
```json
{ "id": "+8618126101015", "name": "Test Contact" }
```

---

#### DELETE `/api/contacts/{id}`
删除联系人，同时删除该联系人的所有短信。

---

#### GET `/api/conversation`
获取会话列表。

---

#### POST `/api/conversations/{id}/unread`
获取指定联系人的未读短信，并将其标记为已读。

**路径参数**: `id` 为 `contact_id`。

**响应**: `[Sms]`

---

### 3.5 电话号码管理

#### POST `/api/phone-numbers/import`
批量导入 ICCID/MSISDN 到 SIM 卡。

**请求体**:
```json
{
  "entries": [
    { "iccid": "8944010000000000001", "msisdn": "447700000001" },
    { "iccid": "8944010000000000002", "msisdn": "447700000002" }
  ]
}
```

**响应**: `202 Accepted`
```json
{ "status": "started" }
```

---

#### POST `/api/phone-numbers/barcode-scan`
扫描条码记录 ICCID/MSISDN。

**请求体**:
```json
{ "iccid": "8944010000000000001", "msisdn": "447700000001" }
```

**校验规则**: ICCID 必须以 `8944` 开头且 20 位；MSISDN 为 11 位英国号段。

---

#### GET `/api/phone-numbers/barcode-scans`
获取未导入的条码扫描记录。

---

#### DELETE `/api/phone-numbers/barcode-scans`
清空未导入的扫描记录。

**响应**:
```json
{ "status": "cleared" }
```

---

#### POST `/api/phone-numbers/barcode-scans/import`
将扫描到的 MSISDN 写入 SIM 卡。

**响应**:
```json
{ "imported_count": 5 }
```

---

#### POST `/api/phone-numbers/call-exchange`
通过互拨发现手机号。

**响应**:
```json
{ "status": "started" }
```

---

#### POST `/api/phone-numbers/sms-exchange`
通过互发短信发现手机号。

**响应**:
```json
{ "status": "started" }
```

---

#### POST `/api/phone-numbers/ussd`
向所有无手机号的 SIM 发送 USSD。

**请求体**:
```json
{ "code": "*#100#" }
```

---

#### GET `/api/phone-numbers/status`
获取号码发现任务进度。

**响应**: `PhoneNumberTask`

```json
{
  "running": true,
  "task_type": "call-exchange",
  "total": 10,
  "done": 4,
  "current": "COM3",
  "errors": [],
  "results": [
    { "com_port": "COM3", "sim_id": "8901...", "phone_number": "+447700000001", "status": "Success", "message": "" }
  ]
}
```

---

### 3.6 火狐狸（Firefox）平台集成

#### GET `/api/settings/firefox-api-key`
获取已保存的火狐狸 API Key。

**响应**:
```json
{ "api_key": "your-api-key" }
```

---

#### PUT `/api/settings/firefox-api-key`
保存火狐狸 API Key。

**请求体**:
```json
{ "api_key": "your-api-key" }
```

---

#### GET `/api/firefox/countries`
获取支持的国家/地区列表。

**响应**:
```json
[
  { "id": "eng", "prefix": "44", "name": "United Kingdom" }
]
```

---

#### POST `/api/firefox/upload`
将本地 SIM 手机号上传到火狐狸平台。

**请求体**:
```json
{
  "sim_ids": ["8901234567890123456"],
  "country_id": "eng"
}
```

**响应**:
```json
{
  "message": "Upload completed",
  "uploaded_count": 10,
  "batch_ids": ["batch-123"],
  "results": [{ "code": "0", "data": "ok" }]
}
```

---

#### POST `/api/firefox/batch-status`
查询批量任务状态。

**请求体**:
```json
{ "batch_id": "batch-123" }
```

---

#### GET `/api/firefox/batch-uploads`
获取本地批量上传历史（最近 100 条）。

---

#### POST `/api/firefox/delete-batch`
按手机号批量删除平台号码。

**请求体**:
```json
{
  "entries": [
    { "country_id": "eng", "phone_num": "447700000001" },
    { "country_id": "eng", "phone_num": "447700000002" }
  ]
}
```

---

#### POST `/api/firefox/delete-batch-by-id`
按本地 batch_id 删除平台号码。

**请求体**:
```json
{ "batch_id": "batch-123" }
```

---

#### POST `/api/firefox/delete-country`
按国家删除平台号码。

**请求体**:
```json
{ "country_id": "eng" }
```

---

#### POST `/api/firefox/delete-all`
清空本地所有国家码及批量上传历史。

---

#### GET `/api/firefox/wait-list`
获取平台待处理列表。

---

#### GET `/api/firefox/result-list`
查询平台结果列表。

**查询参数**: `country_id`, `phone_num`, `item_id`

---

#### POST `/api/firefox/upload-sms`
手动上传单条短信到平台。

**请求体**:
```json
{
  "country_id": "eng",
  "phone_num": "447700000001",
  "sms_content": "Your code is 123456"
}
```

---

#### GET `/api/firefox/platform-items`
获取平台项目（Platform Item）列表。

---

#### GET `/api/firefox/platform-items/{item_id}`
获取指定项目详情及关联短信列表。

**查询参数**: `sim_id`（可选）

---

#### GET `/api/firefox/platform-statistics`
获取平台项目统计（按项目和 SIM 聚合）。

**响应**:
```json
[
  {
    "item_id": "1001",
    "item_name": "Instagram",
    "country_id": "eng",
    "phone_num": "447700000001",
    "iccid": "8901...",
    "total_sms": 10,
    "uploaded_sms": 8,
    "failed_sms": 2
  }
]
```

---

#### GET `/api/firefox/platform-rejection-reasons`
获取平台 rejection reason 统计 Top 列表。

**响应**:
```json
[
  { "reason": "Phone number already exists", "count": 5 }
]
```

---
### 3.6.1 大厅计费/收益（Money）

#### GET `/api/firefox/money-stats`
按串口统计每张 SIM 的等待/接收/成功上传/失败短信数与收益金额。

**响应示例**:
```json
[
  {
    "com_port": "COM3",
    "phone_number": "+447700000001",
    "sim_id": "8901...",
    "imsi": "234100123456789",
    "country_code": "eng",
    "platform_connected": true,
    "waiting_sms_count": 1,
    "received_sms_count": 20,
    "successful_uploaded_sms_count": 18,
    "failed_sms_count": 2,
    "money_earning": 9.0,
    "earning_item_names": "WhatsApp|Instagram"
  }
]
```

---

#### GET `/api/firefox/money-items`
按关键字搜索平台项目（用于「项目」下拉框）。

**查询参数**: `keyword`（可选）、`limit`（可选，默认 200，最大 1000）

---

#### GET `/api/firefox/money-item-earning`
获取指定项目的成功接码数量。

**查询参数**: `item_id`

**响应示例**:
```json
{ "item_id": "1001", "success_count": 42 }
```

---

#### GET `/api/firefox/money-item-platform-prices`
获取指定项目在各国家的大厅参考单价列表。

**查询参数**: `item_id`

**响应示例**:
```json
[
  { "country_id": "eng", "country_title": "+44/英格兰/england", "item_uprice": 0.5 }
]
```

---

#### POST `/api/firefox/money-item-price`
更新指定项目的本地单价（用于收益计算，不影响平台真实单价）。

**请求体**:
```json
{ "item_id": "1001", "item_uprice": 0.5 }
```

---

#### GET `/api/firefox/money-sms-detail`
查询指定 SIM / 项目下的短信明细（用于对账）。

**查询参数**: `sim_id`（可选）、`item_id`（可选）

---
### 3.7 上传重试队列

#### GET `/api/firefox/upload-retry/stats`
获取重试队列统计。

**响应**:
```json
{ "total_items": 10, "ready_for_retry": 3, "dead_letter_items": 1 }
```

---

#### GET `/api/firefox/upload-retry/queue`
获取待重试项目列表。

---

#### GET `/api/firefox/upload-retry/dead-letter`
获取已超出最大重试次数的项目列表。

---

#### POST `/api/firefox/upload-retry/{id}/retry`
立即手动重试指定项目。

**响应**:
```json
{ "message": "Item scheduled for immediate retry" }
```

---

#### DELETE `/api/firefox/upload-retry/{id}`
从重试队列中删除指定项目。

**响应**:
```json
{ "message": "Item deleted from retry queue" }
```

---

### 3.8 语音通话

#### GET `/api/calls`
分页查询通话记录。

**查询参数**: `sim_id`, `limit`, `offset`

**响应**:
```json
{
  "data": [
    { "id": "call-1", "sim_id": "8901...", "phone": "+8618126101015", "direction": "outbound", "status": "ended" }
  ],
  "total": 10
}
```

---

#### GET `/api/calls/sse`
通话事件实时 SSE 流。

---

#### POST `/api/calls/make`
拨打电话。

**请求体**:
```json
{ "sim_id": "8901...", "phone": "+8618126101015" }
```

---

#### POST `/api/calls/answer`
接听来电。

**请求体**:
```json
{ "sim_id": "8901..." }
```

---

#### POST `/api/calls/hangup`
挂断通话。

**请求体**:
```json
{ "sim_id": "8901..." }
```

---

#### GET `/api/calls/{id}/recording`
下载通话录音（AMR 格式）。

**响应**: `Content-Type: audio/amr`

---

#### GET `/api/calls/{id}/transcript`
获取通话转写文本。

**响应**: `Content-Type: text/plain; charset=utf-8`

---

### 3.9 MMS 彩信

彩信收发流程：

1. **配置**：发送前用 `PUT /api/sim-cards/{sim_id}/mms-profile` 配置运营商的 APN、MMSC 和代理。
2. **发送**：`POST /api/mms` 把任务放入队列，返回 `202` 和任务 `id`。后台按 SIM 依次发送，用 `GET /api/mms/{id}` 查询结果。
3. **接收**：网关收到彩信通知后自动下载并解码内容。接收的彩信通过 `GET /api/mms/inbox` 查询。
4. **删除**：发件和收件都可以按 id 删除，也可以按 SIM 批量删除。

#### POST `/api/mms`
发送彩信（异步）。

**请求体**:
```json
{
  "sim_id": "8901...",
  "to": "+8618126101015",
  "subject": "Hello",
  "attachments": [
    {
      "filename": "image.jpg",
      "content_type": "image/jpeg",
      "base64": "/9j/4AAQ..."
    }
  ]
}
```

**响应**: `202 Accepted`
```json
{ "id": "mms-123", "status": "queued" }
```

| 字段 | 必填 | 说明 |
|------|------|------|
| `sim_id` | 是 | 发送卡 ICCID（必须在线，否则 404） |
| `to` | 是 | 对方号码 |
| `subject` | 否 | 主题 |
| `attachments[].filename` | 是 | 文件名，如 `a.jpg`、`text.txt` |
| `attachments[].content_type` | 否 | MIME 类型，如 `image/jpeg`、`text/plain` |
| `attachments[].base64` | 是 | 标准 Base64 编码的文件内容，不带 `data:` 前缀 |

---

#### GET `/api/mms`
分页查询发件（发送任务）。

**查询参数**: `page`（默认 1）、`per_page`（默认 20）

**响应**:
```json
{
  "data": [
    {
      "id": "mms-123",
      "sim_id": "8944...",
      "to_number": "447700000002",
      "subject": "Hello",
      "status": "sent",
      "quectel_err_code": null,
      "http_response_code": 200,
      "error_message": null,
      "created_at": "2026-08-25T10:00:00",
      "updated_at": "2026-08-25T10:00:30"
    }
  ],
  "total": 1, "page": 1, "per_page": 20
}
```

`status`: `queued` 排队 / `sending` 发送中 / `sent` 成功 / `failed` 失败 / `timeout` 超时

---

#### GET `/api/mms/{id}`
发件详情。

**响应**: `{ "job": { ...同上... }, "attachments": [{ "id": "...", "mms_id": "...", "filename": "a.jpg", "content_type": "image/jpeg", "size_bytes": 12345 }] }`

---

#### DELETE `/api/mms/{id}`
删除发件及其附件。`queued` 状态的任务删除即取消发送。

**响应**:
```json
{ "deleted": true, "id": "mms-123", "previous_status": "sent" }
```
- `409`: 正在发送（`sending`），请等发送结束后再删除。
- `404`: 不存在。

---

#### DELETE `/api/mms?sim_id={sim_id}`
删除某张卡的全部发件，正在发送的会保留。

**响应**: `{ "deleted": true, "deleted_count": 5, "sim_id": "8944..." }`

---

#### GET `/api/sim-cards/{sim_id}/mms-profile`
获取 SIM 的 MMS 配置文件（APN/MMSC/代理）。

---

#### PUT `/api/sim-cards/{sim_id}/mms-profile`
设置 SIM 的 MMS 配置文件。

**请求体**:
```json
{
  "apn": "payandgo.o2.co.uk",
  "mmsc": "http://mmsc.mms.o2.co.uk:8002",
  "proxy_host": "82.132.254.1",
  "proxy_port": 8080,
  "mms_send_mode": "modem_direct_attachment_upload",
  "ftp_apn": null
}
```

`mms_send_mode`: `modem_direct_attachment_upload`（默认）或 `host_staged_attachment_upload`。

---

#### GET `/api/mms/inbox`
分页查询收到的彩信。

**查询参数**: `page`（默认 1）、`per_page`（默认 20）

**响应**:
```json
{
  "data": [
    {
      "id": "inbox-1",
      "sim_id": "8944...",
      "sender": "447700000002",
      "transaction_id": "...",
      "content_location": "http://mmsc/...",
      "message_size": 20480,
      "status": "fetched",
      "subject": "Hello",
      "from_address": "447700000002",
      "fetched_at": "2026-08-25T10:01:00",
      "error_message": null,
      "retry_count": 0,
      "created_at": "2026-08-25T10:00:00",
      "updated_at": "2026-08-25T10:01:00"
    }
  ],
  "total": 1, "page": 1, "per_page": 20
}
```

`status`: `notified` 已收到通知 / `fetching` 下载中 / `fetched` 已下载 / `failed` 失败 / `expired` 已过期

---

#### GET `/api/mms/inbox/{id}`
收件详情。

**响应**: `{ "notification": { ...同上... }, "parts": [{ "id": "part-1", "inbox_id": "inbox-1", "content_type": "image/jpeg", "filename": "a.jpg", "size_bytes": 12345 }] }`

---

#### GET `/api/mms/inbox/{id}/parts/{part_id}`
下载彩信内容部件（文字、图片、音频等）。返回原始字节，`Content-Type` 为部件类型，并带有 `Content-Disposition` 文件名。

---

#### DELETE `/api/mms/inbox/{id}`
删除收到的彩信及其全部内容部件。

**响应**: `{ "deleted": true, "id": "inbox-1", "previous_status": "fetched" }`
- `409`: 正在下载（`fetching`），请稍后再删除。
- `404`: 不存在。

---

#### DELETE `/api/mms/inbox?sim_id={sim_id}`
删除某张卡的全部收件，正在下载的会保留。

**响应**: `{ "deleted": true, "deleted_count": 3, "sim_id": "8944..." }`

---

### 3.10 eSIM 管理

> 仅当 `config.toml` 中 `esim_enabled = true` 时启用（否则返回 403），依赖 `lpac` 命令行工具与 PC/SC 读卡器。
> **完整操作流程、错误处理与示例见 [ESIM操作流程.md](ESIM操作流程.md)**。

要点：
- 返回格式统一为 `{ "success": true, "data": ... }` 或 `{ "success": false, "error": "...", "code": lpac错误码 }`。
- 对 Profile 的操作（chip/profiles/download/enable/disable/delete/nickname/notifications）都必须在会话内进行：先 `session/enter`，最后 `session/exit`。未进入会话时返回 409。
- 全机同一时间只允许一个端口处于会话中；每张芯片最多 20 个 Profile，只能启用 1 个。
- 单端口推荐用 `POST /api/esim/{com}/provision` 一键开通；多端口用 `POST /api/esim/batch`。

| 接口 | 需要会话 | 说明 |
|------|----------|------|
| `GET /api/esim/ports` | 否 | 端口列表（eSIM 能力、会话、当前 Profile） |
| `GET /api/esim/{com}/inventory` | 否 | 缓存的 EID/Profile 清单 |
| `POST /api/esim/{com}/inventory/refresh` | 否（自动进出） | 刷新清单 |
| `POST /api/esim/{com}/provision` | 否（自动进出） | 一键开通：下载+启用+处理通知 |
| `PUT /api/esim/msisdn/{iccid}` | 否 | 绑定号码 `{ "phone_number": "..." }` |
| `POST /api/esim/{com}/session/enter` / `exit` | — | 进入/退出会话 |
| `POST /api/esim/{com}/reset` | 否 | ath0 异常恢复并释放会话 |
| `POST /api/esim/{com}/notifications/remove?seq=` | 是 | 仅删除通知（不上报） |
| `POST /api/esim/batch/cancel` | 否 | 取消批量任务 |
| `GET /api/esim/batch/events` | 否 | 批量进度 SSE（事件 `batch`） |

#### GET `/api/esim/ports`
列出可用于 eSIM 操作的串口/读卡器。

**响应**: `{ "success": true, "data": [PortInfo] }`

---

#### POST `/api/esim/{com}/session/enter` / `/session/exit`
进入/退出指定端口的 eSIM(LPA) 会话模式。

---

#### POST `/api/esim/{com}/reset`
重置指定端口的 eSIM 会话。

---

#### GET `/api/esim/{com}/chip`
获取 eUICC 芯片信息（EID 等）。

---

#### GET `/api/esim/{com}/profiles`
获取该端口下已安装的 eSIM Profile 列表。

---

#### POST `/api/esim/{com}/profiles/download`
下载（写入）新的 eSIM Profile。

**请求体**:
```json
{ "activation_code": "LPA:1$smdp.example.com$MATCHING-ID", "confirmation_code": null, "phone_number": "447700000001", "enable": true }
```

也可以用 `smdp` + `matching_id` 代替 `activation_code`。可选字段 `imei`。

**响应**: `{ "success": true, "data": { "iccid": "8944...", "enabled": true, "enable_error": null, "result": {} } }`

---

#### POST `/api/esim/{com}/profiles/enable` / `/profiles/disable`
启用/停用指定 ICCID 的 Profile。

**请求体**:
```json
{ "iccid": "8944...", "refresh_flag": true }
```

---

#### POST `/api/esim/{com}/profiles/delete`
删除指定 ICCID 的 Profile。

**请求体**:
```json
{ "iccid": "8944..." }
```

---

#### POST `/api/esim/{com}/profiles/nickname`
设置 Profile 昵称。

**请求体**:
```json
{ "iccid": "8944...", "nickname": "My Profile" }
```

---

#### GET `/api/esim/{com}/notifications`
获取待处理的 eSIM 通知（GSMA 合规通知）。

---

#### POST `/api/esim/{com}/notifications/process`
处理（发送）指定序号的通知，可选是否同时删除。

**请求体**:
```json
{ "seq": "1", "remove": true }
```

---

#### GET `/api/esim/sources`
扫描配置目录中的二维码图片/文本，返回可用的激活码列表。

---

#### POST `/api/esim/sources/upload`
上传二维码图片或文本文件（`multipart/form-data`），解析出激活码。

---

#### POST `/api/esim/batch`
后台对多个端口依次执行同一操作（每个端口自动 enter/exit）。

**请求体**:
```json
{
  "op": "download",
  "auto_enable": true,
  "replace_existing": false,
  "stop_on_error": false,
  "items": [
    { "com_port": "COM2", "activation_code": "LPA:1$smdp.example.com$ID-1", "phone_number": "447700000001" },
    { "com_port": "COM3", "activation_code": "LPA:1$smdp.example.com$ID-2" }
  ]
}
```

`op`: `download` | `activate` | `deactivate` | `delete` | `refresh`。`activate`/`deactivate`/`delete` 的 `items[]` 可带 `iccid`；`delete` 不带 `iccid` 时需 `"all_profiles": true`。

**响应**: `{ "success": true, "data": { "job_id": "..." } }`

---

#### GET `/api/esim/batch`
查询当前/最近一次批量任务的进度快照：任务 `status` 为 `running|done|cancelled`，每个端口的 `items[].status` 为 `pending|running|ok|failed|skipped`。

---

## 4. 数据模型附录

### Sms
```json
{
  "id": 1,
  "contact_id": "+8618126101015",
  "timestamp": "2026-07-16T08:30:00",
  "message": "hello",
  "sim_id": "8901234567890123456",
  "send": true,
  "status": 1,
  "uploaded_to_platform": false,
  "platform_item_id": null,
  "platform_uploaded_at": null,
  "platform_response": null
}
```

### Contact
```json
{ "id": "+8618126101015", "name": "Test" }
```

### SimCard
```json
{
  "id": "8901234567890123456",
  "imsi": "460001234567890",
  "phone_number": "+8618126101015",
  "alias": "Office",
  "country_code": "CN",
  "created_at": "2026-01-01T00:00:00",
  "updated_at": "2026-07-16T08:00:00"
}
```

### Call
```json
{
  "id": "call-1",
  "sim_id": "8901...",
  "phone": "+8618126101015",
  "direction": "outbound",
  "status": "ended",
  "started_at": "2026-07-16T08:00:00",
  "ended_at": "2026-07-16T08:01:00"
}
```

### FirefoxUploadRetryItem
```json
{
  "id": 1,
  "sms_id": 123,
  "phone_number": "447700000001",
  "country_id": "eng",
  "message": "Your code is 123456",
  "retry_count": 1,
  "max_retries": 5,
  "next_retry_at": "2026-07-16T08:05:00",
  "last_error": "timeout",
  "last_response_code": "502",
  "created_at": "2026-07-16T08:00:00",
  "updated_at": "2026-07-16T08:01:00"
}
```

---

## 5. 使用 Postman 测试

提供两个 Postman v2.1 集合：

| 文件 | 内容 |
|------|------|
| `doc/postman/sms-gateway.postman_collection.json`（`postman/` 下有相同副本） | 全部 API：健康检查、短信、彩信、SIM/AT、联系人、通话、接码平台、eSIM、号码管理、火狐狸平台、上传重试、大厅计费 |
| `doc/postman/sms-gateway-esim.postman_collection.json` | eSIM 专用，按操作流程排序：准备 → 手动流程 → 一键开通 → Profile 管理 → 批量 → 异常恢复 |

### 导入步骤
1. 打开 Postman，选择 `File` → `Import`，然后选择上面的 JSON 文件。
2. 打开集合的 `Variables`，修改 `baseUrl`、`username`、`password`、`sim_id`、`phone` 等为实际值。
3. 集合根级别已配置 `Basic Auth`（使用 `{{username}}`/`{{password}}`），子请求自动继承。
4. 部分请求带测试脚本，会把返回的 ID 自动写回变量，后续请求可以直接使用：
   - 发送短信后写入 `sms_id`。
   - 发送彩信后写入 `mms_id`。
   - 查询彩信收件后写入 `mms_inbox_id` / `part_id`。
   - eSIM 下载或列出 Profile 后写入 `iccid`。
   - 批量操作后写入 `job_id`。

### 主要变量
| 变量名 | 默认值 | 说明 |
|--------|--------|------|
| `baseUrl` | `http://127.0.0.1:8080` | 网关地址 `http://<server_host>:<server_port>` |
| `username` / `password` | `admin` / `123456` | `config.toml` 中的账号密码 |
| `sim_id` | `REPLACE_WITH_SIM_ICCID` | 收发所用 SIM 的 ICCID |
| `sim_phone` | `447700000001` | 发送卡自身号码（可代替 `sim_id`） |
| `phone` | `447700000002` | 对方号码 |
| `com_port` | `COM2` | AT 指令串口 |
| `sms_id` / `mms_id` / `mms_inbox_id` / `part_id` | 自动回填 | 短信/彩信 ID |
| `call_id` | `REPLACE_WITH_CALL_ID` | 通话记录 ID |
| `platform_id` | `worldcode` | 平台 ID：`worldcode` 或 `redline` |
| `com` | `COM2` | eSIM 操作的串口 |
| `iccid` | 自动回填 | eSIM Profile ICCID |
| `activation_code` | `LPA:1$smdp.example.com$MATCHING-ID` | eSIM 激活码 |
| `smdp` / `matching_id` | — | 分开填写激活信息时使用 |
| `esim_phone` | `447700000001` | eSIM Profile 对应号码 |
| `seq` / `job_id` | 自动回填 | eSIM 通知序号 / 批量任务 ID |
| `country_id`、`batch_id`、`retry_id`、`item_id`、`firefox_api_key` | — | 火狐狸平台相关 |

---

## 6. 注意事项

1. 所有 `/api` 接口都必须携带 Basic Auth 头，否则返回 `401`。
2. 发送短信或彩信前，请确保发送卡在线（`GET /api/sims/info` 中能找到该 `sim_id`）。
3. 彩信发送是异步的。`202` 只表示已进入队列，结果需要通过 `GET /api/mms/{id}` 查看。
4. 火狐狸平台接口依赖 API Key，调用前请先配置 `/api/settings/firefox-api-key`。
5. SSE 接口在 Postman v10+ 中支持 Stream 视图；也可以用浏览器 `EventSource` 或 `curl -N` 测试。
6. 二进制接口（录音、彩信部件）返回原始字节，在 Postman 中可以用 "Send and Download" 保存为文件。
7. 删除操作不可恢复。按 SIM 批量删除前，请确认 `sim_id` 正确。
