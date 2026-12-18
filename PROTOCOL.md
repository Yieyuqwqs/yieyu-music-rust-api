# 夜雨协议 v1（yieyu/v1）

自有协议，路径/参数/响应/音质词/错误码全自有。别人对齐咱，不对齐任何上游。

## 鉴权
业务接口请求头带 `x-yieyu-key: <密钥>`。服务内限流，默认每密钥每分钟 90 次。

## 健康检查
`GET /yieyu/v1/health`
响应：`{"ok":true,"service":"yieyu-music-rust-api","protocol":"yieyu/v1","platforms":["netease","kuwo","kugou","migu","bilibili","qq"]}`

## 解析
`POST /yieyu/v1/resolve`
请求体：`{"platform":"netease|kuwo|kugou|migu|bilibili|qq","track_id":"26598946","quality":"studio","duration_seconds":328,"title":"成都","artist":"赵雷"}`。title/artist 可选但强烈建议带：原平台付费/QQ匿名/风控拿不到完整链时，服务端按歌名+歌手+曲长（差≤15秒严格匹配）跨源去酷我/网易/酷狗补完整链，失败 detail 带 class 分类（paid_rights/qq_anonymous/risk_control/region/placeholder_only）。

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

## 账号（QQ音乐扫码）
`POST /yieyu/v1/accounts/qq/qr/start` 拿二维码图 base64
`POST /yieyu/v1/accounts/qq/qr/check` 轮询 66 待扫/67 待确认/0 成功/65 过期
`GET /yieyu/v1/accounts/qq/status` 状态与是否有 cookie
`GET /yieyu/v1/accounts/qq/qr/page?key=<密钥>` 手机扫码页

## 平台
- `netease` 网易云：weapi 加密形态，扫码授权后付费歌完整链。
- `kuwo` 酷我：官方 anti.s 形态，匿名完整链；探不到总大小或占位片段（<512KB）不交链，报档按大小/曲长算真实码率。
- `kugou` 酷狗：官方 getdata 形态，track_id 形如 `hash|album_id`，hash 本身定档；getdata 被风控时退 playInfo 免费档，报档按 bitrate/大小算，探不到总大小或占位片段（<512KB）不交链。
- `migu` 咪咕：官方 pc/listen 形态，track_id 形如 `copyrightId|contentId`，toneFlag SQ 无损/HQ 320k/PQ 128k 梯子，探不到总大小或占位片段（<512KB）不交链，报档按大小/曲长算。
- `bilibili` B站：官方 pagelist+playurl dash 形态，track_id 形如 `BVxxxx` 或 `BVxxxx|cid`；匿名 dash 音频最高约 204kbps 报 standard 不冒充，探不到总大小或占位片段（<512KB）不交链。CDN 拉流必须带请求头 `Referer: https://www.bilibili.com/`（无头 403），播放端对齐时带上。
- `qq` QQ音乐：官方 musicu vkey 形态，track_id 是 songmid，文件名前缀 F000 无损/M800 320k/M500 128k 梯子；匿名 purl 空被拒，扫码授权后免费歌完整链，探不到总大小或占位片段（<512KB）不交链。
