use dsbot::{
    discord::incoming::{
        Context, aliases, assets, channel_info, convert, convert_in_guild, place, reacted_with,
        reaction,
    },
    models::{FileAttachment, IncomingMessage},
    net::HttpClient,
    textutil::render_custom_emoji,
};
use serde_json::{Value, json};
use std::collections::HashSet;

mod reference;

fn snapshot(m: IncomingMessage) -> Value {
    fn file(f: &FileAttachment) -> Value {
        json!({"filename":f.filename,"content_type":f.content_type,"size":f.size,"fetch":f.fetch.is_some()})
    }
    let images: Vec<_> = m
        .images
        .iter()
        .map(|i| {
            let mut v = file(&i.file);
            v["kind"] = json!(i.kind);
            v
        })
        .collect();
    let files: Vec<_> = m.files.iter().map(file).collect();
    assert!(m.links_parsed);
    json!({"message_id":m.message_id,"channel_id":m.channel_id,"guild_id":m.guild_id,
        "author_id":m.author_id,"author_name":m.author_name,"text":m.text,"is_bot":m.is_bot,
        "parent_id":m.parent_id,"category_id":m.category_id,"reply_to_id":m.reply_to_id,
        "reply_to_bot":m.reply_to_bot,"mentions_bot":m.mentions_bot,"images":images,"files":files,
        "stickers":m.stickers,"links":m.links,"received_at":m.received_at,"trigger":m.trigger,"asked":m.asked,
        "awaiting_embeds":m.awaiting_embeds,"from_owner":m.from_owner,"mentioned":m.mentioned,"private":m.private})
}

#[test]
fn incoming_messages_match_the_reference() -> Result<(), Box<dyn std::error::Error>> {
    let data = reference::load("incoming");
    let aliases = aliases(data["aliases"].as_str().unwrap());
    let http = HttpClient::new()?;
    let own_ids = HashSet::from([400]);
    let cases = reference::recompute(&data["cases"], |case| {
        let ctx = Context {
            http: &http,
            bot_id: 999,
            own_ids: &own_ids,
            parent: None,
            category: None,
            aliases: &aliases,
            dm_guild: case[0]["guild_id"].is_null().then_some(1),
        };
        json!([case[0], snapshot(convert(&case[0], &ctx).unwrap())])
    });
    reference::settle(
        "incoming",
        json!({"aliases": data["aliases"], "expected": aliases, "cases": cases}),
    );
    Ok(())
}

fn guild() -> Value {
    json!({"id":"1","name":"公园",
        "roles":[{"id":"1","permissions":"1024"},{"id":"55","name":"小助手","tags":{"bot_id":"999"}}],
        "members":[{"user":{"id":"999"},"nick":"小D","roles":["55"]},{"user":{"id":"11"},"nick":"明明"}],
        "channels":[{"id":"100","type":0,"name":"庭院","parent_id":"3","permission_overwrites":[]}],
        "emojis":[{"id":"23","name":"yes","roles":["55"],"animated":true},{"id":"24","name":"no","roles":["66"]},
            {"id":"25","name":"bird","roles":[]},{"id":"26","name":"sale","available":false}],
        "stickers":[{"name":"晴天","id":"42"},{"name":"过期","id":"41","available":false}]
    })
}

#[test]
fn members_roles_replies_and_forwards() {
    let http = HttpClient::new().unwrap();
    let mut ctx = Context {
        http: &http,
        bot_id: 999,
        own_ids: &HashSet::from([400]),
        parent: Some(100),
        category: Some(3),
        aliases: &[],
        dm_guild: None,
    };
    let guild = guild();
    let mut body = json!({"id":"501","channel_id":"101","guild_id":"1","type":19,
        "author":{"id":"12","username":"张三"},"member":{"nick":"小张"},"mentions":[{"id":"11","username":"小明"},{"id":"33","bot":true}],
        "mention_roles":["55"],"content":"<@!11> <@&55> <#100> @everyone",
        "message_reference":{"channel_id":"101","message_id":"400"},"referenced_message":{"author":{"id":"11"}}});
    let m = convert_in_guild(&body, &ctx, &guild).unwrap();
    assert_eq!(m.text, "@明明 @小助手 #庭院 @\u{200b}everyone");
    assert_eq!(m.author_name, "小张");
    assert_eq!(m.mentioned, vec![(11, "明明".into())]);
    assert_eq!((m.parent_id, m.category_id), (Some(100), Some(3)));
    assert!(m.mentions_bot && m.addressed() && !m.reply_to_bot);
    body["mentions"] = json!([{"id":"999"}]);
    body["mention_roles"] = json!([]);
    body["referenced_message"] = Value::Null;
    let m = convert(&body, &ctx).unwrap();
    assert!(m.mentions_bot && m.reply_to_bot);
    body["author"]["bot"] = true.into();
    assert!(!convert(&body, &ctx).unwrap().addressed());
    body["type"] = 6.into();
    assert!(convert(&body, &ctx).is_none());
    body["type"] = 0.into();
    body["author"]["id"] = "999".into();
    assert!(convert(&body, &ctx).is_none());
    body["author"]["id"] = "12".into();
    ctx.dm_guild = Some(1);
    assert!(convert(&body, &ctx).is_none());
    body["guild_id"] = Value::Null;
    assert!(convert(&body, &ctx).is_none());
    body["author"]["bot"] = false.into();
    let m = convert_in_guild(&body, &ctx, &guild).unwrap();
    assert!(m.private && m.addressed() && !m.text.contains("庭院"));
    assert_eq!((m.parent_id, m.category_id), (None, None));
}

#[test]
fn only_discord_cdn_links_are_eligible_and_embeds_do_not_inject_readable_links() {
    let http = HttpClient::new().unwrap();
    let ctx = Context {
        http: &http,
        bot_id: 999,
        own_ids: &HashSet::new(),
        parent: None,
        category: None,
        aliases: &[],
        dm_guild: None,
    };
    let body = json!({"id":5,"channel_id":1,"guild_id":1,"author":{"id":7},"content":"试试看",
        "attachments":[
            {"filename":"a.png","size":100,"url":"https://cdn.discordapp.com.bad.example.com/file"},
            {"filename":"b.png","size":100,"url":"https://cdn.discordapp.com@127.0.0.1/"},
            {"filename":"c.png","size":100,"url":"http://media.discordapp.net/file"},
            {"filename":"d.png","size":100000000,"url":"https://media.discordapp.net/file"},
            {"filename":"e.png","size":100,"url":"https://media.discordapp.net/file"}],
        "embeds":[{"type":"rich","title":"卡片","description":"https://example.org/injected",
            "thumbnail":{"proxy_url":"https://media.discordapp.net/p.jpg?key=secret"}}]});
    let m = convert(&body, &ctx).unwrap();
    assert_eq!(
        m.images
            .iter()
            .map(|i| i.file.fetch.is_some())
            .collect::<Vec<_>>(),
        [false, false, false, false, true, true]
    );
    assert!(m.links_parsed && m.links.is_empty() && m.text.contains("injected"));
    assert_eq!(m.images.last().unwrap().file.filename, "p.jpg");
}

/// 中文名字会被 Discord 改掉，要用原来的，不然它说不出是哪个文件，也对不上“看看那个购物清单”。
#[test]
fn attachments_keep_the_names_people_gave_them() {
    let http = HttpClient::new().unwrap();
    let ctx = Context {
        http: &http,
        bot_id: 999,
        own_ids: &HashSet::new(),
        parent: None,
        category: None,
        aliases: &[],
        dm_guild: None,
    };
    let body = json!({"id":5,"channel_id":1,"guild_id":1,"author":{"id":7},"content":"",
        "attachments":[
            {"filename":"fc89a7bd9b7da3a3.pdf","title":"扫描的通知"},
            {"filename":"-GBK.txt","title":"购物清单-GBK"},
            {"filename":"main.rs"},
            {"filename":"notes.TXT","title":"notes.txt"},
            {"filename":"Dockerfile","title":""},
            {"filename":"3f95c1a15c67fb9f.jpg","title":"竖着拍的菜单","content_type":"image/jpeg"}]});
    let m = convert(&body, &ctx).unwrap();
    let names: Vec<_> = m.files.iter().map(|f| f.filename.as_str()).collect();
    assert_eq!(
        names,
        [
            "扫描的通知.pdf",
            "购物清单-GBK.txt",
            "main.rs",
            "notes.txt",
            "Dockerfile"
        ]
    );
    assert_eq!(m.images[0].file.filename, "竖着拍的菜单.jpg");
}

#[test]
fn public_requires_confirmed_permission_and_parent() {
    let mut g = guild();
    let mut ch = g["channels"][0].clone();
    let location = place(&g, &ch).unwrap();
    assert!(location.public);
    assert_eq!((location.parent_id, location.category_id), (None, Some(3)));
    let mut thread = json!({"id":"102","type":11,"parent_id":"100"});
    let p = place(&g, &thread).unwrap();
    assert!(p.public);
    assert_eq!((p.parent_id, p.category_id), (Some(100), Some(3)));
    thread["type"] = 12.into();
    let p = place(&g, &thread).unwrap();
    assert!(!p.public && p.private_thread);
    thread["type"] = 11.into();
    g["channels"][0]["nsfw"] = true.into();
    assert!(!place(&g, &thread).unwrap().public);
    g["channels"] = json!([]);
    assert!(!place(&g, &thread).unwrap().public);
    ch["permission_overwrites"] = json!([{"id":"1","type":0,"deny":"1024","allow":"0"}]);
    assert!(!place(&g, &ch).unwrap().public);
    ch["permission_overwrites"] = Value::Null;
    assert!(!place(&g, &ch).unwrap().public);
    ch["guild_id"] = "2".into();
    assert!(place(&g, &ch).is_none());
}

#[test]
fn guild_assets_are_filtered_sorted_and_dm_has_no_server_stickers() {
    let g = guild();
    let bot = json!({"id":999,"username":"bot"});
    let info = channel_info(&g, &g["channels"][0], &bot, None);
    assert_eq!(
        (
            info.guild_name.as_str(),
            info.channel_name.as_str(),
            info.bot_name.as_str()
        ),
        ("公园", "庭院", "小D")
    );
    assert_eq!(info.emojis, ["bird", "yes"]);
    assert_eq!(info.emoji_ids, [25, 23]);
    assert_eq!(info.stickers, ["晴天"]);
    let dm = channel_info(
        &g,
        &Value::Null,
        &bot,
        Some(&json!({"id":"11","username":"这个人"})),
    );
    assert_eq!(
        (dm.dm_user, dm.dm_with.as_deref()),
        (Some(11), Some("明明"))
    );
    assert!(dm.stickers.is_empty() && assets(&g, 999, true).stickers.is_empty());
    assert_eq!(reaction("YES", &g, 999), "yes:23");
    assert_eq!(reaction(":bird:", &g, 999), "bird:25");
    assert_eq!(reaction("<a:renamed:23>", &g, 999), "yes:23");
    assert_eq!(reaction("🐦", &g, 999), "🐦");
}

#[test]
fn custom_emojis_keep_their_ids_also_in_forwards_and_with_duplicate_names() {
    let http = HttpClient::new().unwrap();
    let ctx = Context {
        http: &http,
        bot_id: 999,
        own_ids: &HashSet::new(),
        parent: None,
        category: None,
        aliases: &[],
        dm_guild: None,
    };
    let body = json!({"id":"501","channel_id":"100","guild_id":"1","type":0,"author":{"id":"12"},
        "content":"看 <:cry:12345>","message_reference":{"type":1,"channel_id":"9","message_id":"8"},
        "message_snapshots":[{"message":{"content":"<a:dance:67890><:cry:11111>"}}]});
    let m = convert(&body, &ctx).unwrap();
    assert!(m.text.contains(":cry:") && m.text.contains(":dance:"));
    let seen: Vec<_> = m.emojis.iter().map(|e| (e.name.as_str(), e.id)).collect();
    assert_eq!(seen, [("cry", 12345), ("dance", 67890)]);

    // 两个都叫 yes：发出去时用的是排在前面的那个，说明也要写它的。
    let mut g = guild();
    let twin = json!({"id":"3","name":"yes","roles":[]});
    g["emojis"].as_array_mut().unwrap().push(twin);
    let info = channel_info(&g, &g["channels"][0], &json!({"id":"999"}), None);
    assert_eq!(
        (info.emojis, info.emoji_ids),
        (vec!["bird".into(), "yes".into()], vec![25, 23])
    );
    assert_eq!(reaction("yes", &g, 999), "yes:23");
    let usable = assets(&g, 999, false).emojis;
    let said = render_custom_emoji(":yes:", &usable);
    assert!(said.ends_with(":yes:23>"), "{said}");
}

#[test]
fn a_reaction_is_a_server_emoji_or_the_character_itself() {
    let server = reacted_with(&json!({"id":"12345","name":"cry","animated":false})).unwrap();
    assert_eq!((server.id, server.name.as_str()), (12345, "cry"));
    let plain = reacted_with(&json!({"id":null,"name":"👍🏽"})).unwrap();
    assert_eq!((plain.id, plain.name.as_str()), (0, "👍🏽"));
    // 表情已经从服务器删掉了，只剩 ID。
    assert!(reacted_with(&json!({"id":"12345","name":null})).is_none());
    assert!(reacted_with(&Value::Null).is_none());
}
