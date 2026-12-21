//! The web receiver's words (win/web.rs): its menu, the question about a new browser. The language is the one
//! Windows speaks (lang.rs).

use crate::lang::Lang;

pub struct Words {
    pub title: &'static str,
    pub on: &'static str,
    pub open_on_tv: &'static str,
    pub no_network: &'static str,
    pub copy: &'static str,
    pub qr: &'static str,
    pub show_on: &'static str,
    pub allowed: &'static str,
    pub forget: &'static str,
    pub ask_title: &'static str,
    pub ask_text: &'static str,
    pub allow: &'static str,
    pub deny: &'static str,
    pub failed: &'static str,
    pub came: &'static str,
}

const EN: Words = Words {
    title: "Web Receiver",
    on: "Let Browsers Watch This Screen",
    open_on_tv: "Open in a browser on the TV:",
    no_network: "No network",
    copy: "Copy Address",
    qr: "Show QR Code",
    show_on: "Show the Screen on",
    allowed: "Allowed browsers:",
    forget: "Forget",
    ask_title: "Let a browser watch this screen?",
    ask_text: "wants to show this screen. Allow it only if it shows this code:",
    allow: "Allow",
    deny: "Deny",
    failed: "The web receiver is off",
    came: "A browser is in",
};

const RU: Words = Words {
    title: "Веб-приёмник",
    on: "Разрешить браузерам смотреть этот экран",
    open_on_tv: "Откройте в браузере на ТВ:",
    no_network: "Нет сети",
    copy: "Скопировать адрес",
    qr: "Показать QR-код",
    show_on: "Показать экран на",
    allowed: "Разрешённые браузеры:",
    forget: "Забыть",
    ask_title: "Разрешить браузеру смотреть этот экран?",
    ask_text: "хочет показывать этот экран. Разрешите, только если там этот код:",
    allow: "Разрешить",
    deny: "Запретить",
    failed: "Веб-приёмник выключен",
    came: "Подключился браузер",
};

const UK: Words = Words {
    title: "Веб-приймач",
    on: "Дозволити браузерам дивитися цей екран",
    open_on_tv: "Відкрийте в браузері на ТБ:",
    no_network: "Немає мережі",
    copy: "Скопіювати адресу",
    qr: "Показати QR-код",
    show_on: "Показати екран на",
    allowed: "Дозволені браузери:",
    forget: "Забути",
    ask_title: "Дозволити браузеру дивитися цей екран?",
    ask_text: "хоче показувати цей екран. Дозвольте, лише якщо там той самий код:",
    allow: "Дозволити",
    deny: "Не дозволяти",
    failed: "Веб-приймач вимкнено",
    came: "Підключився браузер",
};

pub fn get(lang: Lang) -> &'static Words {
    match lang {
        Lang::En => &EN,
        Lang::Ru => &RU,
        Lang::Uk => &UK,
    }
}
