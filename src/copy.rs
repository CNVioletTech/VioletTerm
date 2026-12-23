//! 界面上的成句文案，都放在这里，方便以后改字和翻译。

pub const APP_NAME: &str = "SSH Tool";

pub const BANNER_TITLE: &str = "连服务器，不用折腾";
pub const BANNER_SUB: &str = "管好常用连接，也能直接开本地终端。";
pub const BANNER_NOTE: &str = "不保存密码，连接前会核对指纹";
pub const BTN_CONNECT: &str = "连接服务器";
pub const BTN_LOCAL: &str = "打开本地终端";
pub const EMPTY_TITLE: &str = "还没连过服务器";
pub const EMPTY_SUB: &str = "先新建一个连接，连过后会显示在这里。";
pub const QUICK_NEW: &str = "添加一台服务器";
pub const QUICK_FILES: &str = "上传和下载文件";
pub const QUICK_FORWARD: &str = "把端口转到本地";
pub const QUICK_SETTINGS: &str = "调整终端和外观";
pub const GROUP_ADD: &str = "给服务器分个类";
pub const COMING: &str = "还在开发中";
pub const KEY_NEW_TITLE: &str = "第一次连接，核对服务器指纹";
pub const KEY_NEW_BODY: &str = "指纹用来确认连对了服务器，防止被冒充。请和管理员给的或服务器本身的指纹比对，一致再继续。";
pub const KEY_CHANGED_TITLE: &str = "服务器指纹变了，已拦下连接";
pub const KEY_CHANGED_BODY: &str = "这台服务器的指纹和上次记的不一样。可能是重装过系统，也可能有人在冒充。请先找管理员核实，确认没问题后再连接。";
pub const AUTH_FAILED: &str = "用户名或密码不对，请检查后再试。";
pub const CONNECT_FAILED: &str = "连不上服务器，请检查地址、端口和网络。";
pub const PASSWORD_NOTE: &str = "这一版不保存密码，仅本次使用";
