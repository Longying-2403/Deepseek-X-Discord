//! 与 Python test_links_images.PublicOnly 对应。所有拒绝案例都在发起连接之前完成。
use dsbot::net::{Http, HttpClient, address_is_public, check_url, host_of};

#[test]
fn public_only_including_embedded_addresses() {
    for ip in [
        "8.8.8.8",
        "1.1.1.1",
        "2606:4700:4700::1111",
        "::ffff:8.8.8.8",
        "64:ff9b::808:808",
        "2002:808:808::1",
    ] {
        assert!(address_is_public(ip.parse().unwrap()), "{ip}");
    }
    for ip in [
        "10.0.0.1",
        "172.16.5.4",
        "192.168.1.1",
        "127.0.0.1",
        "169.254.169.254",
        "100.64.1.1",
        "0.0.0.0",
        "0.1.2.3",
        "224.0.0.1",
        "255.255.255.255",
        "::1",
        "::",
        "fe80::1",
        "fc00::1",
        "::ffff:192.168.1.1",
        "::192.168.1.1",
        "64:ff9b::c0a8:101",
        "2002:c0a8:101::1",
        "64:ff9b:1::808:808",
        "2001:db8::1",
        "2001:0:ab::",
        "::ffff:100.127.1.1",
        "198.18.0.1",
        "198.51.100.1",
        "192.0.2.1",
        "203.0.113.10",
        "240.0.0.1",
        "ff02::1",
    ] {
        assert!(!address_is_public(ip.parse().unwrap()), "{ip}");
    }
}

#[test]
fn literal_and_normalized_hosts_are_both_checked() {
    for url in [
        "https://example.com/a.png",
        "http://8.8.8.8/x.jpg",
        "https://img.example.co.jp/x",
        "http://example.com:443/x",
        "https://例子.台湾/a.png",
        "https://[2606:4700:4700::1111]/image",
    ] {
        assert!(check_url(url, None).is_ok(), "{url}");
    }
    for url in [
        "ftp://example.com/a",
        "file:///etc/passwd",
        "http://example.com:8080/",
        "http://user:pass@example.com/",
        "http://@example.com/",
        "http://localhost/",
        "http://LOCALHOST./x",
        "http://nas.local/",
        "http://nas/",
        "http://router.lan/",
        "http://192.168.1.10/",
        "http://[::1]/",
        "http://127.1/",
        "http://2130706433/",
        "http://0x7f000001/",
        "http://017.0.0.1/",
        "http://10.0.0.1.nip.io.local/",
        "https://example.com:99999/",
        "http:///x",
        "not a url",
        "http://１２７.０.０.１/x.jpg",
        "http://127.0.0。1/x.jpg",
        "http://192.168.1．1/cam.jpg",
        "http://192.168.1.１/cam.jpg",
        "http://ｌｏｃａｌｈｏｓｔ/x",
        "http://nas．local/x",
        "http://［::1］/x",
        "http://[fe80::1%25eth0]/x",
        "https://example.com\\@localhost/",
        "https://%31%32%37.0.0.1/",
        "https://exa\tmple.com/a",
        "http://0x08080808",
        "http://host.home.arpa/",
    ] {
        assert!(check_url(url, None).is_err(), "{url}");
    }
    assert_eq!(host_of("https://UsEr@Example.COM:443/a.png"), "example.com");
    assert_eq!(host_of("not a url"), "");
}

#[test]
fn domain_allowlist_matches_labels_but_cannot_relax_private_blocks() {
    let allow = Some(["pbs.twimg.com"].as_slice());
    for url in [
        "https://pbs.twimg.com/media/a.jpg",
        "https://IMG.PBS.TWIMG.COM./a.png",
    ] {
        assert!(check_url(url, allow).is_ok(), "{url}");
    }
    for url in [
        "https://other.com/a.jpg",
        "https://pbs.twimg.com.evil.com/a.jpg",
        "https://otherpbs.twimg.com/a.jpg",
        "https://pbs.twimg.com@evil.com/a.jpg",
    ] {
        assert!(check_url(url, allow).is_err(), "{url}");
    }
    assert!(check_url("https://192.168.1.1", Some(&["192.168.1.1"])).is_err());
    assert!(check_url("https://example.com", Some(&[])).is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn download_and_short_link_do_not_accept_private_endpoints() {
    let client = HttpClient::new().unwrap();
    for url in [
        "http://localhost/",
        "https://[::1]/",
        "http://10.2.3.4/",
        "http://127.1/",
    ] {
        let err = client.fetch(url, 512, None).await.unwrap_err();
        assert!(err.not_sent && !err.transient);
        assert!(client.redirect_target(url).await.unwrap_err().not_sent);
    }
}
