//! 界面上的成句文案，都放在这里，方便以后改字和翻译。

pub const APP_NAME: &str = "SSH Tool";

pub const BANNER_TITLE: &str = "连服务器，不用折腾";
pub const BANNER_SUB: &str = "管好常用连接，按分组就能很快找到主机。";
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

pub const REMEMBER_NOTE: &str = "密码存进系统钥匙串，不会写进配置文件";
pub const REMEMBER_KEY_NOTE: &str = "口令会存进系统钥匙串，不会写进配置文件";
pub const KEY_FILE_NOTE: &str = "只记住文件位置，不会复制密钥内容";
pub const PASSPHRASE_NEEDED: &str = "这个密钥文件设了口令，输入口令才能继续。";
pub const PASSPHRASE_WRONG: &str = "密钥口令不对，重新输入后再试";
pub const KEY_FILE_UNREADABLE: &str = "文件读不了，请检查它还在不在、有没有读取权限。";
pub const NOT_A_KEY: &str = "这不是可用私钥，请换一个，别选 .pub 公钥。";
pub const KEY_REJECTED: &str = "服务器不认这把密钥，换一把或检查公钥配置";
pub const KEYCHAIN_FAILED: &str = "登录成功，但密码没存进系统钥匙串，下次还要输。";
pub const TEST_PASSED: &str = "连接成功";
pub const DELETE_HOST: &str = "只从软件里删掉这台主机的记录，不影响服务器。";
pub const DELETE_GROUP: &str = "删除分组后，组里的主机会移到「默认分组」，不会被删。";
pub const NOT_FOUND: &str = "没找到匹配内容";
pub const DELETE_REMOTE: &str = "服务器没有回收站，删了找不回来。文件夹里的东西也会一起删掉。";
#[cfg(not(windows))]
pub const DELETE_LOCAL: &str = "会移到系统废纸篓，还能从里面找回来。";
#[cfg(windows)]
pub const DELETE_LOCAL: &str = "会移到系统回收站，还能从里面找回来。";
pub const SAME_FOR_ALL: &str = "后面遇到同名文件都这样处理";
pub const FOLDER_EMPTY: &str = "这个文件夹是空的";
pub const REMOTE_UNWRITABLE: &str = "服务器上没有写入权限，换个文件夹或检查权限";
pub const REMOTE_UNREADABLE: &str = "服务器上没有读取权限，不能打开或下载，检查权限后再试";
pub const REMOTE_MISSING: &str = "服务器上找不到文件或文件夹，可能被删或改名，刷新看看";
pub const REMOTE_REFUSED: &str = "服务器拒绝了操作，检查是不是磁盘满了或不允许这样改";
pub const LOCAL_DENIED: &str = "本地没有读写权限，检查权限或换个文件夹";
pub const LOCAL_MISSING: &str = "本地找不到文件或文件夹，可能被删或改名，刷新看看";
pub const LOCAL_FULL: &str = "本地磁盘满了，存不下，清理空间后再试";
pub const NAME_TAKEN: &str = "这个名字已经有了，换一个再试";
pub const NAME_CLASH: &str = "目标位置有同名的，文件和文件夹没法互相覆盖，先改名";
pub const NAME_BAD: &str = "名字里有不能用的符号，改掉后再试";
pub const FILE_ODD: &str = "设备、管道这类特殊文件没法传，改选普通文件再传";
pub const FILE_SHORT: &str = "传完大小对不上，没保存，可能被别的程序改了，再传一次";
pub const FILES_ODD: &str = "传完了，{n} 个管道、设备等特殊文件传不了，已跳过";
pub const NO_SFTP: &str = "这台服务器没开文件传输（SFTP），联系管理员开启";
pub const TRANSFER_LOST: &str = "连接断开，传到一半的文件已删掉，重连后再传";
pub const TRANSFER_LEFT: &str = "上传断线，没传完的 .part 文件重连后会自动删掉";
pub const TRANSFER_ASIDE: &str = "覆盖服务器文件时断线，旧文件没丢，暂时改名叫 {name}，重连后会自动放回原处";
pub const FOLDER_HUGE: &str = "文件夹内容太多或层级太深，已停止处理，分开传或分开删";
pub const FILES_NEED_HOST: &str = "还没连上任何服务器，先连一台再管理文件";
pub const RECENT_EMPTY: &str = "还没连接过服务器，连过的会显示在这里";
pub const GROUP_EMPTY: &str = "这个分组里还没有主机，添加后会显示在这里";
