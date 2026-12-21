//! The words of the code window (win/code.rs). The language is the one
//! Windows speaks (lang.rs).

use crate::lang::Lang;

pub struct Words {
    pub allow_first: &'static str,
    pub allow_only: &'static str,
    pub the_tv: &'static str,
    pub title: &'static str,
    pub prompt: &'static str,
    pub hint: &'static str,
    pub cancel: &'static str,
}

const EN: Words = Words {
    allow_first: "asks its person first: press Allow on the TV, then type here the code it shows.",
    allow_only: "asks its person: press Allow on the TV.",
    the_tv: "The TV",
    title: "Pair with",
    prompt: "Type the 6-digit code the TV shows:",
    hint: "The code is in a corner of the TV's screen (or in its notifications); the TV may ask Allow first. OK \
           lights up once all six digits are in.",
    cancel: "Cancel",
};

const RU: Words = Words {
    allow_first: "сначала спрашивает на своём экране: нажмите «Разрешить» на ТВ, затем введите здесь код, который он покажет.",
    allow_only: "спрашивает на своём экране: нажмите «Разрешить» на ТВ.",
    the_tv: "ТВ",
    title: "Сопряжение с",
    prompt: "Введите 6-значный код с экрана ТВ:",
    hint: "Код — в углу экрана ТВ (или в его уведомлениях); сначала ТВ может спросить «Разрешить». OK загорится, \
           когда введены все шесть цифр.",
    cancel: "Отмена",
};

const UK: Words = Words {
    allow_first: "спершу питає на своєму екрані: натисніть «Дозволити» на ТБ, а потім введіть тут код, який він покаже.",
    allow_only: "питає на своєму екрані: натисніть «Дозволити» на ТБ.",
    the_tv: "ТБ",
    title: "Сполучення з",
    prompt: "Введіть 6-значний код з екрана ТБ:",
    hint: "Код — у кутку екрана ТБ (або в його сповіщеннях); спершу ТБ може попросити «Дозволити». OK запрацює, \
           коли введете всі шість цифр.",
    cancel: "Скасувати",
};

pub fn get(lang: Lang) -> &'static Words {
    match lang {
        Lang::En => &EN,
        Lang::Ru => &RU,
        Lang::Uk => &UK,
    }
}
