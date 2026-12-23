//! 界面上的成句文案，都放在这里，方便以后改字和翻译。

pub const APP_NAME: &str = "SSH Tool";

pub const BANNER_TITLE: &str = "连服务器，不用折腾";
pub const BANNER_SUB: &str = "管好常用连接，也能直接开本地终端。";
pub const BANNER_NOTE: &str = "密码存进系统钥匙串，连接前会核对服务器指纹";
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

// 下面带〔待写〕的，等 Gemini 额度恢复后换成正式的句子。
pub const REMEMBER_NOTE: &str = "密码存进系统钥匙串，不会写进配置文件";
pub const KEY_FILE_NOTE: &str = "只记住文件位置，不会复制密钥内容";
pub const PASSPHRASE_NEEDED: &str = "〔待写〕请输入密钥口令";
pub const PASSPHRASE_WRONG: &str = "密钥口令不对，重新输入后再试";
pub const KEY_FILE_UNREADABLE: &str = "〔待写〕读不了密钥文件";
pub const NOT_A_KEY: &str = "〔待写〕这个文件不是能用的私钥";
pub const KEY_REJECTED: &str = "服务器不认这把密钥，换一把或检查公钥配置";
pub const KEYCHAIN_FAILED: &str = "〔待写〕密码没存进系统钥匙串";
pub const TEST_PASSED: &str = "连接成功";
pub const DELETE_HOST: &str = "只从软件里删掉这台主机的记录，不影响服务器。";
pub const DELETE_GROUP: &str = "删除分组后，组里的主机会移到「默认分组」，不会被删。";
pub const NOT_FOUND: &str = "没找到匹配内容";
pub const RECENT_EMPTY: &str = "〔待写〕还没有最近连接";
pub const GROUP_EMPTY: &str = "〔待写〕这个分组是空的";
