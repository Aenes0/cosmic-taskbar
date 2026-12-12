// SPDX-License-Identifier: GPL-3.0-only

//! Words the taskbar and the menu share, in Portuguese or English, as the system's language is.

pub struct Common {
    pub untitled: &'static str,
    pub close_window: &'static str,
    pub close_all_windows: &'static str,
}

pub const PT: Common = Common {
    untitled: "Sem título",
    close_window: "Fechar janela",
    close_all_windows: "Fechar todas as janelas",
};

pub const EN: Common = Common {
    untitled: "Untitled",
    close_window: "Close window",
    close_all_windows: "Close all windows",
};

pub fn common() -> &'static Common {
    if crate::shared::locale::portuguese() { &PT } else { &EN }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_common_words_are_the_ones_both_had() {
        assert_eq!(PT.untitled, "Sem título");
        assert_eq!(PT.close_window, "Fechar janela");
        assert_eq!(PT.close_all_windows, "Fechar todas as janelas");
        assert_eq!(EN.untitled, "Untitled");
        assert_eq!(EN.close_window, "Close window");
        assert_eq!(EN.close_all_windows, "Close all windows");
    }
}
