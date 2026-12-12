// SPDX-License-Identifier: GPL-3.0-only

//! The taskbar's words, in Portuguese or English, as the system's language is.

pub struct Texts {
    pub pin: &'static str,
    pub unpin: &'static str,
    pub close_window: &'static str,
    pub close_all: &'static str,
}

const PT: Texts = Texts {
    pin: "Fixar na barra de tarefas",
    unpin: "Desafixar da barra de tarefas",
    close_window: crate::shared::texts::PT.close_window,
    close_all: crate::shared::texts::PT.close_all_windows,
};

const EN: Texts = Texts {
    pin: "Pin to taskbar",
    unpin: "Unpin from taskbar",
    close_window: crate::shared::texts::EN.close_window,
    close_all: crate::shared::texts::EN.close_all_windows,
};

pub fn texts() -> &'static Texts {
    if crate::shared::locale::portuguese() { &PT } else { &EN }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bar_says_the_common_words() {
        assert_eq!(PT.close_window, crate::shared::texts::PT.close_window);
        assert_eq!(PT.close_all, crate::shared::texts::PT.close_all_windows);
        assert_eq!(EN.close_window, crate::shared::texts::EN.close_window);
        assert_eq!(EN.close_all, crate::shared::texts::EN.close_all_windows);
    }
}
