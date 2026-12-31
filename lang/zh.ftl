# luch-win 简体中文：托盘菜单、窗口与通知。所有语言使用相同的 id 与 { $参数 }；缺失的条目会回退到英文。

## 托盘：菜单与通知 (words/tray.rs)

tray-showing-on = 正在投屏到
tray-none-yet = 尚未发现电视
tray-stop = 停止投屏
tray-search = 重新搜索
tray-watch = 查看电视的活跃状态
tray-miracast-search = 菜单打开时搜索 Miracast 电视
tray-maybe-screen = 可能是屏幕
tray-no-wifi-direct = 本机不支持 Wi-Fi Direct 搜索
tray-autostart = 随 Windows 启动
tray-explorer = 在资源管理器菜单中添加“在电视上显示”
tray-quit = 退出 Luch
tray-allow = 允许本机访问电视
tray-ended = 投屏已结束
tray-failed = 无法投屏
tray-explorer-done = “在电视上显示”已加入资源管理器菜单和“发送到”菜单，适用于
tray-started = Luch 已在通知区域：点击它选择电视
tray-paired = 已配对：以后会自动允许本机连接
tray-sound = 发送本机声音
tray-show-screen = 显示屏幕
tray-sound-only = 仅声音（作为扬声器）
tray-speakers = 扬声器
tray-play-sound-late = 播放本机声音（约延迟 { $seconds } 秒）
tray-louder = 增大音量
tray-quieter = 减小音量
tray-mute = 静音
tray-turn-off = 关闭电视
tray-show-file = 显示文件…
tray-add-tv = 通过地址或链接添加电视…
tray-add-title = 添加电视
tray-add-text = 电视的地址，或其二维码链接：
tray-added = 已添加：现在显示在菜单中
tray-screen = 屏幕
tray-codec = 编解码器
tray-codec-auto = 自动
tray-quality = 画质
tray-preset-auto = 自动 · 匹配电视分辨率
tray-preset-low = 低 · 720p
tray-preset-balanced = 均衡 · 1080p
tray-preset-high = 高 · 2K
tray-preset-max = 最高 · 4K
tray-bitrate = 码率
tray-sound-format = 声音格式
tray-sound-format-auto = 自动
tray-sound-format-opus = Opus
tray-sound-format-pcm = PCM（未压缩）
tray-receive-pcm = 以未压缩方式接收声音 (PCM)
tray-turned-off = 已关闭
tray-volume = 音量
tray-muted = ，已静音
tray-forget = 忘记配对
tray-forgotten = 已忘记：下次连接时会再次显示配对码
tray-receive = 在本机接收投屏
tray-receive-failed = 无法在本机接收
tray-sound-lost = 电视上没有声音
tray-sound-lost-text = 画面会继续播放，Luch 会持续重试。
tray-sound-blocked = Windows 不允许 Luch 录制本机声音。通常是杀毒软件拦截（例如卡巴斯基）：请在其设置中允许 Luch 访问录音设备。
tray-off = 关闭
tray-turn-on = 开机
tray-turning-on = 正在开机
tray-by = 唤醒方式
tray-wol = 网络唤醒 (Wake-on-LAN)
tray-ble = 遥控器的蓝牙信号，由另一台 Luch 设备发出
tray-no-way = 暂未知唤醒方式：请在电视开机时先投屏一次
tray-no-way-xgimi = 待机时会断开网络：仅能通过遥控器蓝牙信号唤醒
tray-forget-tv = 忘记此电视
tray-at-start = Luch 启动时自动镜像
tray-allow-input = 允许电视控制本机
tray-reports = 来自电视的问题报告
tray-reports-check = 立即询问电视
tray-reports-folder = 打开文件夹
tray-reports-none = 未保留任何报告
tray-reports-new = 新的问题报告
tray-reports-log = 保存电视日志（隐藏地址与名称）
tray-auto-reports = 自动发送崩溃报告
tray-update-to = 更新到 { $version }
tray-update-page = 下载 Luch { $version }…
tray-update-after = 投屏结束后更新到 { $version }
tray-updating = 正在更新到 { $version }…
tray-update-check = 检查更新
tray-update-auto = 自动检查更新
tray-update-ready = Luch { $version } 已就绪
tray-update-ready-text = 点击此处更新。Windows 会询问一次是否允许 Luch 更改设备：请点击“是”。
tray-update-out-text = 点击此处打开下载页面。
tray-update-none = 当前 Luch ({ $version }) 已是最新版本
tray-update-waits = 投屏结束后将更新 Luch
tray-update-now-text = 投屏已结束：点击此处更新。Windows 会询问是否允许 Luch 更改设备：请点击“是”。
tray-update-failed = 无法更新 Luch
tray-updated = Luch 已更新到 { $version }
tray-calibrate = 使用麦克风校准声音
tray-one-window = 单个窗口
tray-no-windows = 没有可显示的窗口
tray-several = 在多台电视上播放…
tray-latency = 延迟实验室
tray-present = 演示…
tray-present-filter = PDF 或图片
several-title = 在多台电视上播放
several-all = 所有电视显示此屏幕
several-all-detail = 各处画面与声音完全同步
several-music = 每个房间播放音乐
several-music-detail = 仅发送本机声音，电视作为扬声器
several-split = 画面在此处，声音在别处
several-split-detail = 画面只在一台电视上，声音在其余电视上与之同步
several-tvs = 电视：
several-picture-on = 画面显示在：
several-here = 本机扬声器也同步发声
several-here-detail = 本机声音与电视对齐；本机屏幕本身不做延迟
several-play = 播放
several-cancel = 取消
tray-tick-two = 请勾选两台及以上电视（或一台电视加本机扬声器）

## 网页接收端 (words/web.rs)

web-title = 网页接收端
web-on = 允许浏览器观看此屏幕
web-open-on-tv = 在电视的浏览器中打开：
web-no-network = 无网络
web-copy = 复制地址
web-qr = 显示二维码
web-show-on = 在此显示屏幕
web-allowed = 已允许的浏览器：
web-forget = 忘记
web-ask-title = 允许浏览器观看此屏幕？
web-ask-text = 请求显示此屏幕。仅当它显示此验证码时才允许：
web-allow = 允许
web-deny = 拒绝
web-failed = 网页接收端已关闭
web-came = 已有浏览器接入

## 本机作为接收端 (words/receive.rs)：发送方名称之后

receive-allow = 允许
receive-deny = 拒绝
receive-wants-show = 请求在本机显示其屏幕。此连接未加密。
receive-wants-pair = 请求在本机显示其屏幕。请在其设备上输入此验证码：
receive-allowed = 已获准在本机投屏
receive-paired = 已配对：以后会自动允许接入
receive-refused = 已拒绝
receive-showing = 正在此处显示其屏幕
receive-playing = 正在此处播放其声音
receive-ended = 已停止投屏
receive-control-on = 现在可在其窗口中控制本机键盘、鼠标和手柄。按右 Ctrl 停止（或开始）控制
receive-control-off = 不再控制本机键盘和鼠标
receive-title-control = 正由此处控制（右 Ctrl：释放控制）
receive-title-paused = 右 Ctrl：从此处控制

## 已配对电视请求投屏 (words/screen_ask.rs)

screen-ask-question = { $tv } 请求显示此电脑的屏幕。
screen-ask-question-always = { $tv } 请求显示此电脑的屏幕。选择“始终允许”后不再询问。
screen-ask-allow = 允许
screen-ask-allow-always = 始终允许
screen-ask-deny = 拒绝
screen-ask-menu = 当电视请求此屏幕时
screen-ask-first = 先询问，然后可始终允许
screen-ask-first-allowed = 允许（始终允许）
screen-ask-every = 每次询问
screen-ask-never = 从不
screen-ask-showing = { $tv } 正在显示此屏幕（由它发起）

## 配对码窗口 (words/code.rs)

code-allow-first = 会先询问其使用者：请在电视上按“允许”，然后在此输入电视显示的验证码。
code-allow-only = 会询问其使用者：请在电视上按“允许”。
code-the-tv = 电视
code-title = 与以下设备配对
code-prompt = 输入电视显示的 6 位验证码：
code-hint = 验证码位于电视屏幕一角（或通知中）；电视可能要求先按“允许”。输满 6 位后“确定”会亮起。
code-cancel = 取消

## 未安装 Luch 的电视 (tvs/words.rs)

tv-connecting = 正在连接 { $tv }…
tv-allow-on-tv = { $tv } 可能先要求其使用者确认：请在电视上按“允许”。
tv-showing = 正在通过 { $way } 将屏幕显示在 { $tv } 上。
tv-sound-over = 本机声音正通过 { $way } 在 { $tv } 上播放。
tv-code-prompt = 输入 { $tv } 显示的 { $n } 位验证码：
tv-code-hint = 验证码已显示在电视屏幕上。输满 { $n } 位后“确定”会亮起。
tv-airplay-prompt = 输入电视上的验证码（{ $tv } 当前显示）：
tv-airplay-hint = 验证码已显示在电视屏幕上，通常为 { $n } 位。输入后“确定”会亮起。
tv-airplay-hint-unknown = 验证码已显示在电视屏幕上。输入后“确定”会亮起。
tv-airplay-wait = 电视将在 { $n } 秒后接受验证码。
tv-airplay-early = { $tv } 在 { $n } 秒内拒绝尝试：之后请重新在电视屏幕上查看验证码并输入。
tv-password-prompt = 输入 { $tv } 的 AirPlay 密码：
tv-pair-title = 与 { $tv } 配对
tv-native = Windows 的“连接”(Win+K)…
tv-native-note = 不在网络中的 Miracast 电视需通过 Wi-Fi Direct 连接，Windows 仅在其“连接”面板中支持：请在那里选择 { $tv }。
tv-forget-pairing = 忘记 AirPlay 配对
tv-toggle = 暂停 / 播放
tv-stop-playing = 停止播放
tv-plays = { $tv } 正通过 { $way } 播放。
tv-ended = { $tv } 已播放完毕。
tv-show-screen-slow = 屏幕 (DLNA)：延迟数秒
tv-showing-slow = 屏幕以实时视频方式通过 DLNA 发送到 { $tv }：电视填满缓冲后会延迟数秒。幻灯片和图片效果尚可，不适合鼠标操作或视频播放。
tv-not-shown = 电视未打开播放器。在电视上打开 Luch 即可开始播放（会等待一分钟）。若要自动打开：在电视上的 Luch 设置中开启“自动打开投屏”。
tv-nobody-opened = 没有人打开电视上的投屏

## 报告问题 (report_words.rs)

report-menu = 报告问题…
report-title = 报告问题
report-what = 出了什么问题？
report-tv = 电视 { $tv } 报告了一个问题：请在此描述
report-attach = 附加文件…
report-send = 发送
report-save = 保存
report-cancel = 取消
report-no-files = 未附加文件。电视日志会一并发送。
report-sending = 正在发送报告…
report-failed = 报告未发送
report-thanks = 感谢反馈！
report-thanks-number = 报告编号：{ $number }
report-cannot-send = 此版本无法发送报告。请保存文件后自行发送给我们。
report-files-not-sent = 以下文件未随报告发送：
report-thanks-later = 一旦能连接到服务器，将自动发送。
report-close = 关闭
report-delivered = 报告 { $number } 已送达
report-given-up = 报告 { $number } 无法送达：{ $why }
report-refused = 未发送：{ $why }。报告已保存在此文件夹：请自行将文件发送给我们。

## 移动到 (handover.rs)：置灰的电视、移动失败原因及其说明

move-to = 移动到
move-moving-already = 正在移动此播放
move-no-video = 不支持播放视频
move-no-screen = 无法显示此屏幕
move-no-sound = 无法播放此声音
move-why-not-started = 未能开始
move-why-not-started-30 = 30 秒内未能开始
move-why-not-allowed = 未获电视允许
move-why-busy = 电视正忙
move-why-could-not-start = 电视无法启动播放
move-why-picture = 电视无法播放此图片
move-why-refused = 电视拒绝了请求
move-why-nobody = 电视上无人响应
move-why-no-answer = 电视无响应
move-why-no-code = 未输入验证码
move-why-screen = 电视无法显示此屏幕
move-moved = 已移动到 { $to }
move-failed = 无法移动到 { $to }：{ $why }。
move-failed-still-on = 无法移动到 { $to }：{ $why }。仍在 { $on } 上播放。

## 播放结束及其按钮 (show.rs)

show-stopped-elsewhere = 另一台设备停止了播放
show-stopped-by = { $who } 停止了播放
show-button-previous = 上一个
show-button-play = 播放
show-button-pause = 暂停
show-button-back = 后退 10 秒
show-button-forward = 快进 10 秒
show-button-next = 下一个
show-button-stop = 停止播放

## 仅共享一个窗口并被最小化 (monitor.rs)

hidden-window = “{ $tv }”上仅显示一个窗口，而该窗口现已最小化：电视只收到声音。请重新打开该窗口，或下次共享整个屏幕。

## 电视暂时无法控制本机 (input/)：通知标题与正文

input-elevated-title = { $tv } 无法控制此处的程序
input-elevated-text = 前台或鼠标指针下有一个权限高于 Luch 的程序（例如以管理员身份运行），Windows 不允许 Luch 控制它。请直接在本机使用该程序的键盘和鼠标；对于以管理员身份运行的程序，以管理员身份启动 Luch 也有帮助。
input-elevated-app-title = { $tv } 无法控制 { $app }
input-elevated-app-text = { $app } 以管理员身份运行，Windows 只允许同样以管理员身份运行的程序控制它。请直接在本机使用键盘和鼠标，或以管理员身份启动 Luch。
input-secure-title = { $tv } 此刻无法控制本机
input-secure-text = Windows 正在显示 UAC 提示或锁屏（安全桌面），只能用本机自身的键盘和鼠标操作。请在本机完成操作，之后电视的控制会自动恢复。

## AirPlay 配对在某一步失败 (tvs/words.rs)：{ $step } 为步骤

pair-step-no-code = 电视未显示验证码 ({ $step })。请重试。
pair-step-busy = 电视正在连接另一台设备 ({ $step })。请稍候再试。
pair-step-not-now = 电视当前不接受新连接 ({ $step })。请稍后再试。
pair-step-not-started = 电视未开始连接 ({ $step })。请重试。
pair-step-code-unconfirmed = 电视未确认验证码 ({ $step })。请重试：它会显示新的验证码。
pair-step-tv-unconfirmed = 电视在最后一步未确认自身 ({ $step })。请重试：它会显示新的验证码。
pair-step-unknown-pc = 电视已不再识别此电脑 ({ $step })。请重新连接：它会显示新的验证码。
pair-step-other = 电视在步骤 { $step } 结束了连接。请重试：它会显示新的验证码。

## 请求其他设备投屏 (ask_for.rs)

ask-for-menu = 请求投屏
ask-for-looking = 正在搜索设备…
ask-for-none = 未找到可请求的设备
ask-for-pair-first = { $name }：请先从该设备向此处投屏一次
ask-for-cancel = 取消请求
ask-for-connecting = 正在询问 { $name }…
ask-for-waiting = 正在等待 { $name } 上确认
ask-for-starting = { $name } 正在开始投屏
ask-for-shown = { $name } 正在向此处投屏
ask-for-not-started = { $name } 未能开始。请重试，或在其上主动发起。
ask-for-denied = { $name } 拒绝了请求。
ask-for-denied-retry = { $name } 拒绝了请求。请在 { $wait } 后重试。
ask-for-never = { $name } 已设置为从不向此处投屏。
ask-for-not-paired = 尚未与 { $name } 配对。请先从该设备向此处投屏一次。
ask-for-busy = { $name } 正在处理其他请求。
ask-for-busy-retry = { $name } 正忙于其他请求。请在 { $wait } 后重试。
ask-for-timeout = { $name } 上无人应答。
ask-for-dismissed = { $name } 上已关闭该询问。
ask-for-unavailable = { $name } 此刻无法投屏。
ask-for-failed = 无法连接 { $name }。
ask-for-seconds = { $n } 秒
ask-for-minutes = { $n } 分钟
