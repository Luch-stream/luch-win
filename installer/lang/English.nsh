; The setup's own words in English (luch-win.nsi includes one file per language, after its MUI_LANGUAGE).
; UTF-8 with a BOM, as luch-win.nsi. Every language has the same names; another language is one more file, its
; MUI_LANGUAGE and its !include there.

LangString SecApp ${LANG_ENGLISH} "Luch"
LangString SecAuto ${LANG_ENGLISH} "Start Luch with Windows"
LangString Held ${LANG_ENGLISH} "Luch is still running and could not be closed. Quit Luch (its icon next to the clock) and run the setup again."
LangString Welcome ${LANG_ENGLISH} "Luch shows this computer's screen on your TV.$\r$\n$\r$\nClick Next, then Install."
LangString Components ${LANG_ENGLISH} "Luch can start by itself when anyone signs in to Windows (it then waits next to the clock)."
LangString Finish ${LANG_ENGLISH} "Luch is installed. It waits next to the clock (the ^ arrow may hide it): click it and pick your TV.$\r$\n$\r$\nIt updates itself when a new version comes out."
LangString KeepData ${LANG_ENGLISH} "Also remove your Luch settings and TV pairings?$\n$\nNo keeps them for when Luch is installed again."
