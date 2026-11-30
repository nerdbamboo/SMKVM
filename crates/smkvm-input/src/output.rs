//! Which of the monitors a display output lists is the one it is showing.
//!
//! Windows names a monitor by its device interface path, found by asking the
//! display output it is on (`\\.\DISPLAY2`) for its monitors. An output can
//! list more than one: a monitor that was once there stays listed, attached
//! but not active. A laptop whose own panel is switched off while another
//! screen takes its output lists the panel first and the screen actually
//! shown second, and taking the first named that screen after the panel. The
//! decision is made here, where it can be tested without a desktop.

/// The identifier of the monitor an output is showing, given what the output
/// lists, in its order, as whether each is active and its identifier.
///
/// The first active one; with none active, the first listed, which is what
/// was always taken. An empty identifier names nothing, and the caller falls
/// back on the output's own name, as it always has.
pub fn shown<'a>(listed: &[(bool, &'a str)]) -> Option<&'a str> {
    let &(_, id) = listed
        .iter()
        .find(|(active, _)| *active)
        .or_else(|| listed.first())?;
    (!id.is_empty()).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PANEL: &str =
        r"\\?\DISPLAY#PNL0001#5&1a2b3c4&0&UID4355#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
    const GLASSES: &str =
        r"\\?\DISPLAY#HMD0002#5&1a2b3c4&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";

    #[test]
    fn the_monitor_shown_is_named_not_one_switched_off_listed_before_it() {
        // As found: the panel switched off, a headset on the same output.
        assert_eq!(shown(&[(false, PANEL), (true, GLASSES)]), Some(GLASSES));
    }

    #[test]
    fn a_monitor_alone_on_its_output_is_named_as_before() {
        assert_eq!(shown(&[(true, PANEL)]), Some(PANEL));
    }

    #[test]
    fn with_none_active_the_first_listed_is_kept() {
        assert_eq!(shown(&[(false, PANEL), (false, GLASSES)]), Some(PANEL));
    }

    #[test]
    fn a_monitor_shown_without_a_name_does_not_borrow_another() {
        assert_eq!(shown(&[(true, ""), (false, GLASSES)]), None);
        assert_eq!(shown(&[]), None);
    }
}
