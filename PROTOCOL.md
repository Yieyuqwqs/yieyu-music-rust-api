# 夜雨协议 v1（yieyu/v1）

自有协议，路径/参数/响应/音质词/错误码全自有。别人对齐咱，不对齐任何上游。

## 鉴权
业务接口请求头带 `x-yieyu-key: <密钥>`。服务内限流，默认每密钥每分钟 90 次。

## 健康检查
`GET /yieyu/v1/health`
响应：`{"ok":true,"service":"yieyu-music-rust-api","protocol":"yieyu/v1","platforms":["netease","kuwo","kugou","migu"]}`

## 解析
`POST /yieyu/v1/resolve`
请求体：`{"platform":"netease|kuwo|kugou|migu","track_id":"26598946","quality":"studio","duration_seconds":328}`

音质词（自有）：`studio` 母带 / `lossless` 无损 / `high` 高品 / `standard` 标准。
梯子 studio→lossless→high→standard，完整首链即停，试听链只兜底。报档按真实档，不冒充。

成功：`{"ok":true,"stream":{"url":"https://...","quality":"lossless","trial":false,"expires_in_seconds":1200,"bytes":31234567}}`
失败：`{"ok":false,"error":{"code":"YIEYU_NO_STREAM","message":"没拿到能播的链（账号权益/地区）"}}`

错误码：`YIEYU_UNAUTHORIZED` 密钥不对 / `YIEYU_RATE_LIMITED` 请求太频 /
`YIEYU_PLATFORM_UNSUPPORTED` 平台还没接通 / `YIEYU_QUALITY_INVALID` 音质词不对 /
`YIEYU_NO_STREAM` 没拿到能播的链。

## 账号（网易云扫码）
`POST /yieyu/v1/accounts/netease/qr/start` 拿 unikey 拼二维码
`POST /yieyu/v1/accounts/netease/qr/check` 轮询 801 待扫/802 待确认/803 成功/800 过期
`GET /yieyu/v1/accounts/netease/status` 状态与是否有 cookie（不回 cookie 本体）

## 平台
- `netease` 网易云：weapi 加密形态，扫码授权后付费歌完整链。
- `kuwo` 酷我：官方 anti.s 形态，匿名完整链；探不到总大小或占位片段（<512KB）不交链，报档按大小/曲长算真实码率。
- `kugou` 酷狗：官方 getdata 形态，track_id 形如 `hash|album_id`，hash 本身定档；getdata 被风控时退 playInfo 免费档，报档按 bitrate/大小算，探不到总大小或占位片段（<512KB）不交链。
- `migu` 咪咕：官方 pc/listen 形态，track_id 形如 `copyrightId|contentId`，toneFlag SQ 无损/HQ 320k/PQ 128k 梯子，探不到总大小或占位片段（<512KB）不交链，报档按大小/曲长算。
