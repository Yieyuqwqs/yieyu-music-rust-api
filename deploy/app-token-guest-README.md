# 共享令牌降客人档：操作顺序与说明

## 这件事干什么

软件和旧脚本里内置的共享令牌现在在服务器上是主人档：全音质、能触发
歌曲永久存、不封每日次数。谁把令牌扒出来谁就能白嫖 SVIP 解析刷落盘。

`deploy-app-token-guest.sh` 只改服务器配置，不换二进制、不出 APK：

1. 现读 `/etc/yieyu-music-rust-api.env` 里的 `APP_TOKEN`，算 sha256
   写进 `keys.json`（`id=appshared`，客人档：封顶 high、不落盘、
   每日 600 次、每分钟 90 次，有效期 3650 天）。
2. 删掉 env 里的 `APP_TOKEN` 行，重启解析服务。
3. 自检：health、appshared 客人档、共享令牌查管理口 401、无钥匙解析
   401、共享令牌要 studio 被封顶到 high 以下、解析前后 `cache_songs`
   不变（不落盘）。任一不过自动恢复备份并重启，回滚结果会明说。

降完之后旧软件、旧脚本照常能播，只是共享令牌变成客人档。注意每日
600 次 / 每分钟 90 次是所有还在用共享令牌的旧端合计共用一份额度，
不是每台设备一份。主密钥（`PUBLIC_TOKEN`）不受影响。

令牌真值不进脚本、不进仓库、不打印。脚本输出只有状态和计数。

## 顺序不能反：先建主人钥匙，再跑降档

降档之后，手机如果还靠共享令牌，就只剩客人档。所以先给自己建一把
主人钥匙填进软件，验好全音质，再降共享令牌。

### 第一步：建主人钥匙

打开填入页 `http://47.93.170.110:18083/yieyu/v1/admin/fill`，
填主密钥，名字随便起（比如自己的名字），档位选「主人 全音质可落盘」，
点建钥匙。页面会出预填脚本，脚本里那串 `yieyu_...` 就是主人钥匙，
只出现这一次，存好，别截图发群、别贴聊天。

**过期提醒**：填入页没有有效期选项，页面建的钥匙服务端默认 **30 天**
过期。到期前要重建一把新的并更新软件里填的那串，或者走管理接口建
带 `expires_days` 的长效钥匙（上限 3650 天）。把 30 天这个日子记下，
别等全音质突然没了才想起来。

### 第二步：主人钥匙填进软件卡密框——先认清是哪个框

把主人钥匙填进软件里**夜雨解析通道自己的卡密/钥匙框**，然后播一首
能出无损/母带的歌，确认还是全音质。

**警告**：如果现在看到的卡密框里填的是**金标网关的卡密**，不要覆盖。
金标卡密是给金标网关兜底通道的，盖掉它金标兜底就断了。两个框不是
一回事：

- 夜雨解析的框：填这次新建的主人钥匙（或不填走共享令牌客人档）。
- 金标网关的框：保持原样，一个字别动。

如果软件里暂时找不到夜雨解析自己的钥匙框（只有金标那个），先停在
这一步：要么等软件批把独立钥匙框接上再降档，要么接受降档后自己
手机暂时也是客人档。不要拿主人钥匙去盖金标卡密。

### 第三步：北京机跑降档脚本

在阿里云 Workbench 里整行粘贴这一条（钉死提交，先走镜像、镜像不行
回退直连，下载成功才执行）：

```bash
(curl -fL --connect-timeout 15 --max-time 120 -o /tmp/deploy-app-token-guest.sh https://gh-proxy.com/https://raw.githubusercontent.com/Yieyuqwqs/yieyu-music-rust-api/36f64c93910304038d7f88ac3e4f2c8b7b46685b/deploy/deploy-app-token-guest.sh || curl -fL --connect-timeout 15 --max-time 120 -o /tmp/deploy-app-token-guest.sh https://raw.githubusercontent.com/Yieyuqwqs/yieyu-music-rust-api/36f64c93910304038d7f88ac3e4f2c8b7b46685b/deploy/deploy-app-token-guest.sh) && bash /tmp/deploy-app-token-guest.sh
```

看输出尾巴：

- `MAX_APP_TOKEN_GUEST_OK`：降档成功，验证全过。
- `MAX_APP_TOKEN_GUEST_ABORT`：前置断言没过（比如主密钥为空、
  `APP_TOKEN` 不存在、两者相同），什么都没改。已经降过档再跑一次
  就会报 `APP_TOKEN` 不存在，这是预期，不是故障。
- `MAX_APP_TOKEN_GUEST_FAIL` + `MAX_APP_TOKEN_GUEST_ROLLED_BACK`：
  验证没过，已自动恢复原配置并重启，共享令牌还是主人档。先看
  FAIL 后面写的原因再决定，不要盲目重跑。
- `MAX_APP_TOKEN_GUEST_ROLLBACK_FAILED`：回滚也没恢复，输出里有
  备份路径，手动把备份拷回原位再 `systemctl restart
  yieyu-music-rust-api`，并立刻找 MAX。

### 第四步：手机端到端确认

1. 自己手机（填了主人钥匙）：播歌出声、全音质还在。
2. 没填主人钥匙的旧端/旧脚本：播歌出声，音质封顶 320k。
3. 两边都确认后，删掉脚本输出里那个 env 备份文件
   （`/etc/yieyu-music-rust-api.env.bak-appguest-时间戳`）：它里面有
   主密钥和共享令牌明文，600 权限也别长期留着。keys.json 的备份
   只有哈希，可以留也可以删。

## 两个坑

- **旧 `deploy-align.sh` 不要再跑**：它会把 `APP_TOKEN` 写回 env，
  共享令牌立刻恢复主人档，等于白降。软件仓库那边加废弃守卫之前，
  谁跑谁把洞打开。万一误跑了，重跑本脚本即可再次降档。
- **同期主人播歌会让验证误判**：脚本用解析前后 `cache_songs` 不变
  证明客人档不落盘；如果验证那几秒正好有主人钥匙在播新歌落盘，
  计数会变、脚本会回滚。挑没人播歌的时候跑，FAIL 原因里写了这一条
  时隔一会儿重跑即可。

## 自验

`test-app-token-guest.sh` 用假 systemctl / 假 curl 跑全流程：成功、
封顶失效回滚、落盘计数变化回滚、前置断言拦截、keys.json 不存在
共 30 项断言，输出 `MAX_APP_TOKEN_GUEST_TEST_OK` 为全过。
