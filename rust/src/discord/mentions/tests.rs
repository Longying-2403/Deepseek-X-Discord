use super::*;

fn directory() -> Directory {
    let mut d = Directory::default();
    for (label, id) in [
        ("小雨", 12),
        ("Tom", 13),
        ("Tom Cat", 14),
        ("everyone", 15),
        ("Here", 16),
        ("123", 17),
    ] {
        d.people.add(label, id);
    }
    d.channels.add("茶室", 100);
    d.channels.add("12", 101);
    d
}

#[test]
fn longest_match_respects_case_boundaries_and_ambiguous_names() {
    let mut d = directory();
    let (text, users) = d
        .link("＠小雨，@tOm Cat @tom @Tommy @小雨来 ＃茶室", "这里")
        .unwrap();
    assert_eq!(text, "<@12>，<@14> <@13> @Tommy @小雨来 <#100>");
    assert_eq!(users, vec![12, 14, 13]);
    d.people.add("Tom CAT", 15);
    assert!(d.link("@Tom Cat", "这里").is_none());
    d.people.add("tom", 13);
    assert_eq!(d.link("@Tom @Tom", "这里").unwrap().1, vec![13]);
    d.channels.add("茶室", 200);
    assert!(d.link("#茶室", "这里").is_none());
}

#[test]
fn reserved_names_code_urls_and_other_guilds_do_not_link() {
    let d = directory();
    for s in [
        "@everyone @HERE @123 #12 C#茶室 a@Tom.com /@Tom @Tom_1",
        "https://example.org/@小雨 www.example.org/#茶室 site.org/@Tom",
        "`@小雨` ```\n#茶室\n``` ```@Tom",
        "「别的服」#茶室 和 #茶室（「别的服」服务器）",
        "「别的服」服务器的 帖子「攻略」（在 #茶室）",
        "「别的服」服务器的 #茶室",
    ] {
        assert!(d.link(s, "这里").is_none(), "{s}");
    }
    assert_eq!(d.link("「这里」#茶室", "这里").unwrap().0, "「这里」<#100>");
    let long = format!("{} @小雨", "字".repeat(DISCORD_LIMIT - 4));
    assert!(d.link(&long, "这里").is_none());
}

#[test]
fn model_supplied_ids_are_inert_even_when_no_directory_is_available() {
    let mut raw = "<@123> <@!456> <@&789> <#111> `<#222>`".to_owned();
    neutralize_ids(&mut raw);
    assert_eq!(raw, "‹@123› ‹@!456› ‹@&789› ‹#111› `<#222>`");
}

#[test]
fn reservations_cover_concurrent_rounds_cooldown_and_guild_window() {
    let mut limits = Limits::default();
    let mut users = vec![1, 2, 3, 4];
    let cancel = limits.reserve(10, &mut users, 3, 0.);
    assert_eq!(users, [1, 2, 3]);
    let mut duplicate = vec![1];
    limits.reserve(10, &mut duplicate, 3, 1.);
    assert!(duplicate.is_empty());
    cancel.set(true);
    for uid in 1..=11 {
        let mut users = vec![uid];
        limits.reserve(10, &mut users, 3, 2.);
        assert_eq!(users.is_empty(), uid == 11);
    }
    let mut users = vec![1];
    limits.reserve(20, &mut users, 1, 3.);
    assert_eq!(users, [1]);
    limits.reserve(20, &mut users, 1, 302.);
    assert!(users.is_empty());
    let mut users = vec![1];
    limits.reserve(20, &mut users, 1, 303.);
    assert_eq!(users, [1]);
    limits.reserve(10, &mut users, 1, 602.);
    assert_eq!(users, [1]);
    limits.reserve(10, &mut users, 0, 903.);
    assert!(users.is_empty());
    limits.prune(1202.);
    assert!(limits.0.is_empty());
}
