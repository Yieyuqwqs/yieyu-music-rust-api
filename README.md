# yieyu-music-rust-api（夜雨自有解析 Rust 服务）

纯自有实现、零上游依赖。协议自有（见 `PROTOCOL.md`），别人对齐咱。
公网直达：服务直接对外监听，鉴权与限流在服务内，不套代理转发。无 GC。

## 平台（逐个真字节通）

- `netease` 网易云：weapi 加密形态 + 客户端指纹，扫码授权保活。北京实测《小幸运》完整链 10,555,603 字节 Range 206。
- `kuwo` 酷我：官方 anti.s 形态，匿名完整链；探不到总大小或占位片段不交链，报档按真实码率。北京实测完整链 3,304,978 字节 Range 206。
- `kugou` 酷狗：官方 getdata 形态，风控时退 playInfo 免费档。北京实测完整链 3,007,853 字节 Range 206。
- `migu` 咪咕：官方 pc/listen 形态，toneFlag SQ/HQ/PQ 梯子；海外 cannotCode=440001 地区拦，北京实测完整链 5,249,778 字节 Range 206。

- `bilibili` B站：官方 pagelist+playurl dash 形态，track_id 形如 `BVxxxx|cid`，匿名音频最高约 204kbps 报 standard 不冒充；CDN 拉流须带 Referer 头。

- `qq` QQ音乐：官方 musicu vkey 形态，匿名被拒，ptlogin 扫码授权保活后免费歌完整链。

## 形态

- 梯子 studio→lossless→high→standard，完整首链即停，试听只兜底，报档不冒充。
- 探测缓存 10 分钟 + 失败冷却 45 秒，护账号。
- 密钥只走环境变量 `PUBLIC_TOKEN`，cookie 只存服务器 600 文件，绝不进仓库。

## 跑

```bash
cargo test
cargo build --release
LISTEN_ADDR=0.0.0.0:18083 PUBLIC_TOKEN=<密钥> ./target/release/yieyu-resolve-rust-pilot
```

控制面板 APP + 密钥分发系统最后做：面板带二维码，扫码授权各平台账号、密钥分发扫码领取。
