# luch-win 接收端屏幕上的简体中文文案（使用发送方使用的语言）。所有语言使用相同 id 与 { $参数 }；缺失条目回退英文。

## 有声音无画面 (PROTOCOL.md 4, receiver/no_picture.rs)：{ $who } 为发送方名称。

no-picture-app-hidden = { $who } 正在共享单个应用，而该应用已不在其屏幕上。请在其电脑上打开该应用，即可在此处看到。
no-picture-screen-off = { $who } 的屏幕已关闭。请将其点亮，即可在此处看到。
no-picture-not-made = 声音来自 { $who }，但它未产生画面。请在其电脑上停止投屏后重新开始。
no-picture-not-arriving = 声音来自 { $who }，但画面未传到此电脑。网络丢包：请换一个 Wi-Fi，或让两台设备靠近一些。
no-picture-unknown = 声音来自 { $who }，但暂时没有画面。若一直没有，请在其电脑上停止投屏后重新开始。
