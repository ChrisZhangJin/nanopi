use super::*;

#[test]
fn parse_accepts_canonical_and_short_forms_only() {
    assert_eq!(
        Personality::parse("efficient"),
        Some(Personality::Efficient)
    );
    assert_eq!(Personality::parse("Eff"), Some(Personality::Efficient));
    assert_eq!(Personality::parse("cautious"), Some(Personality::Cautious));
    assert_eq!(Personality::parse(" CAU "), Some(Personality::Cautious));
    assert_eq!(Personality::parse(""), None);
    assert_eq!(Personality::parse("off"), None);
    assert_eq!(Personality::parse("rapid"), None);
}

#[test]
fn short_footer_has_no_prefix_and_tells_modes_apart() {
    assert_eq!(Personality::Efficient.short_footer(), "eff");
    assert_eq!(Personality::Cautious.short_footer(), "caut");
}

#[test]
fn unset_keeps_task_byte_identical() {
    assert_eq!(with_brief_strategy("do it", None), "do it");
    assert_ne!(
        with_brief_strategy("do it", Some(Personality::Efficient)),
        "do it"
    );
}

#[test]
fn strategies_state_fixed_mode_and_cautious_backup_caveat() {
    for p in [Personality::Efficient, Personality::Cautious] {
        assert!(brief_strategy(p).contains("fixed for this dispatch"));
    }
    assert!(brief_strategy(Personality::Cautious).contains("backup"));
    assert!(brief_strategy(Personality::Efficient).contains("end"));
}

#[test]
fn system_prompt_sections_differ_are_short_and_carry_the_policy() {
    let eff = system_prompt_section(Personality::Efficient);
    let cau = system_prompt_section(Personality::Cautious);
    assert_ne!(eff, cau);
    for s in [eff, cau] {
        assert!(s.starts_with("\n\nWork personality: "));
        assert!(
            s.len() < 400,
            "strategy section must stay short: {}",
            s.len()
        );
        assert!(!s.trim().contains('\n'), "one paragraph");
    }
    assert!(eff.contains("results and blockers") && eff.contains("at the"));
    for needle in [
        "verifiable evidence",
        "write or delete",
        "scope",
        "backup",
        "not authorization",
        "confirmation rules still apply",
    ] {
        assert!(cau.contains(needle), "{needle}");
    }
    // Prompt-level only: neither mode names a preference or relaxes a gate.
    for s in [
        eff,
        cau,
        brief_strategy(Personality::Efficient),
        brief_strategy(Personality::Cautious),
    ] {
        for banned in [
            "Economy",
            "Fast",
            "Quality",
            "skip confirmation",
            "without asking",
        ] {
            assert!(!s.contains(banned), "{banned} in {s}");
        }
    }
}
