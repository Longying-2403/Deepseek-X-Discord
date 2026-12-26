"""展开短链接时只连公网地址，不会被骗去打开家里的内网。"""

import unittest

import helpers  # noqa: F401  (设置 sys.path)

from dsbot.net import _check_as_aiohttp_sees_it, address_is_public, check_url


class PublicOnly(unittest.TestCase):
    def test_addresses(self):
        for ip in ("8.8.8.8", "1.1.1.1", "2606:4700:4700::1111", "::ffff:8.8.8.8", "64:ff9b::808:808"):
            self.assertTrue(address_is_public(ip), ip)
        for ip in (
            "10.0.0.1", "172.16.5.4", "192.168.1.1", "127.0.0.1", "169.254.169.254", "100.64.1.1", "0.0.0.0",
            "224.0.0.1", "255.255.255.255", "::1", "::", "fe80::1", "fe80::1%eth0", "fc00::1", "::ffff:192.168.1.1",
            "::192.168.1.1", "64:ff9b::c0a8:101", "2002:c0a8:101::1", "198.18.0.1", "not an ip", "",
        ):  # fmt: skip
            self.assertFalse(address_is_public(ip), ip)

    def test_urls(self):
        for url in ("https://example.com/a.png", "http://8.8.8.8/x.jpg", "https://img.example.co.jp/x", "http://example.com:443/x"):
            self.assertIsNone(check_url(url), url)
        for url in (
            "ftp://example.com/a", "file:///etc/passwd", "http://example.com:8080/", "http://user:pass@example.com/",
            "http://localhost/", "http://LOCALHOST./x", "http://nas.local/", "http://nas/", "http://router.lan/",
            "http://192.168.1.10/", "http://[::1]/", "http://127.1/", "http://2130706433/", "http://0x7f000001/",
            "http://017.0.0.1/", "http://10.0.0.1.nip.io.local/", "https://example.com:99999/", "http:///x", "not a url",
        ):  # fmt: skip
            self.assertIsNotNone(check_url(url), url)

    def test_hosts_written_with_fullwidth_characters(self):
        """aiohttp 会按 IDNA 把全角数字、全角句号换成普通写法：换完是内网地址的一样不连。"""
        for url in (
            "http://１２７.０.０.１/x.jpg", "http://127.0.0。1/x.jpg", "http://192.168.1．1/cam.jpg",
            "http://192.168.1.１/cam.jpg", "http://ｌｏｃａｌｈｏｓｔ/x", "http://nas．local/x", "http://［::1］/x",
        ):  # fmt: skip
            self.assertIsNotNone(check_url(url), url)
        self.assertIsNone(check_url("https://例子.台湾/a.png"))  # 正常的中文域名照样能连

    def test_what_aiohttp_would_really_connect_to(self):
        self.assertIsNotNone(_check_as_aiohttp_sees_it("http://１２７.０.０.１/x.jpg"))
        self.assertIsNone(_check_as_aiohttp_sees_it("https://example.com/a.png"))


if __name__ == "__main__":
    unittest.main()
