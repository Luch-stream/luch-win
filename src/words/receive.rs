//! The words of this PC as a receiver (win/receive.rs): its questions and notifications. The language is the one
//! Windows speaks (lang.rs).

use crate::lang::Lang;

/// The words the person reads, in the language Windows speaks (lang.rs).
pub struct Words {
    pub allow: &'static str,
    pub deny: &'static str,
    pub wants_show: &'static str,
    pub wants_pair: &'static str,
    pub allowed: &'static str,
    pub paired: &'static str,
    pub refused: &'static str,
    pub showing: &'static str,
    pub playing: &'static str,
    pub ended: &'static str,
    pub control_on: &'static str,
    pub control_off: &'static str,
    pub title_control: &'static str,
    pub title_paused: &'static str,
}

const EN: Words = Words {
    allow: "Allow",
    deny: "Deny",
    wants_show: "wants to show its screen on this PC. The connection is not encrypted.",
    wants_pair: "wants to show its screen on this PC. Type this code on it:",
    allowed: "allowed on this PC",
    paired: "paired: from now on it is let in by itself",
    refused: "refused",
    showing: "shows its screen here",
    playing: "plays its sound here",
    ended: "stopped showing",
    control_on: "takes this PC's keyboard, mouse and gamepads in its window now. Right Ctrl stops (and starts) it",
    control_off: "no longer takes this PC's keyboard and mouse",
    title_control: "controlled from here (Right Ctrl: let go)",
    title_paused: "Right Ctrl: control it from here",
};

const RU: Words = Words {
    allow: "Разрешить",
    deny: "Запретить",
    wants_show: "хочет показать свой экран на этом ПК. Соединение не зашифровано.",
    wants_pair: "хочет показать свой экран на этом ПК. Введите на нём этот код:",
    allowed: "разрешён на этом ПК",
    paired: "сопряжён: дальше его пустят без вопросов",
    refused: "отказано",
    showing: "показывает здесь свой экран",
    playing: "играет здесь свой звук",
    ended: "перестал показывать",
    control_on: "теперь управляется клавиатурой, мышью и геймпадами этого ПК в своём окне. Правый Ctrl выключает (и включает) это",
    control_off: "больше не управляется с этого ПК",
    title_control: "управляется отсюда (правый Ctrl: отпустить)",
    title_paused: "правый Ctrl: управлять отсюда",
};

const UK: Words = Words {
    allow: "Дозволити",
    deny: "Не дозволяти",
    wants_show: "хоче показати свій екран на цьому комп’ютері. З’єднання не зашифроване.",
    wants_pair: "хоче показати свій екран на цьому комп’ютері. Введіть на тому пристрої цей код:",
    allowed: "дозволено на цьому комп’ютері",
    paired: "сполучено: надалі під’єднуватиметься без запитань",
    refused: "відмовлено",
    showing: "показує тут свій екран",
    playing: "відтворює тут свій звук",
    ended: "припинив показ",
    control_on: "тепер керується клавіатурою, мишею та геймпадами цього комп’ютера у своєму вікні. Правий Ctrl вимикає (і вмикає) це",
    control_off: "більше не керується з цього комп’ютера",
    title_control: "керується звідси (правий Ctrl: відпустити)",
    title_paused: "правий Ctrl: керувати звідси",
};

pub fn get(lang: Lang) -> &'static Words {
    match lang {
        Lang::En => &EN,
        Lang::Ru => &RU,
        Lang::Uk => &UK,
    }
}
