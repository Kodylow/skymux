import assert from "node:assert/strict";
import { test } from "node:test";
import "../links.js";

const { isSensitive, safeUrl } = globalThis.SkyMuxLinks;
const PAGE = "https://news.example/world";

test("ordinary pages of the same site can be loaded early", () => {
  for (const href of [
    "/2026/12/plane-wifi-explained",
    "/story?id=4821",
    "/world?page=2",
    "/article.html",
    "/how-to-cancel-a-flight-and-get-your-money-back",
    "/news/law-order/a-long-trial-ends",
    "/wiki/Satellite_internet_access",
    "/magazine/archive/2026/12/a-story/68/",
    "https://news.example/sport#latest",
  ]) {
    assert.ok(safeUrl(href, PAGE), href);
  }
});

test("links that could change something are never loaded early", () => {
  for (const href of [
    "/logout",
    "/users/sign_out",
    "/account/log-out?next=/",
    "/signout.php",
    "/cart",
    "/cart/add/42",
    "/checkout",
    "/item/42/delete",
    "/delete-account-and-remove-all-data",
    "/unsubscribe?u=1",
    "/?add-to-cart=99",
    "/index.php?action=logout",
    "/index.php?do=delete&id=4",
    "/item?id=4&vote=up",
    "/post/7?_wpnonce=a1b2c3",
    "/confirm/abc",
    "/%6Cogout",
    "/LogOut",
    "/abmelden",
    "/cerrar-sesion",
    "/verify-email?u=4",
    "/reboot.cgi",
    "/item/7/trash",
    "/item/8/archive",
    "/mark-read?id=5",
    "/clear-history",
    "/invite?x=9f8e7d6c5b4a39281706f5e4",
  ]) {
    assert.equal(safeUrl(href, PAGE), null, href);
  }
});

test("only other https pages of this site count", () => {
  for (const href of [
    "https://other.example/",
    "https://www.news.example/",
    "http://news.example/a",
    "https://me:secret@news.example/a",
    "#comments",
    PAGE,
    `${PAGE}#top`,
    "mailto:a@news.example",
    "javascript:void(0)",
    "/report.pdf",
    "/photo.jpg",
    "/app.dmg",
    "/%E0%A4%A",
    "https://[",
  ]) {
    assert.equal(safeUrl(href, PAGE), null, href);
  }
});

test("nothing is loaded early from routers and other devices at home", () => {
  for (const page of ["https://192.168.1.1/", "https://[fe80::1]/", "https://nas/", "https://printer.local/", "https://box.lan/", "https://hub.home.arpa/"]) {
    assert.equal(safeUrl("/status", page), null, page);
  }
});

test("old copies are never kept of pages for signing in, buying and money", () => {
  for (const path of ["/login", "/users/sign_in", "/#/checkout", "/cart", "/orders/42", "/my-bank/transfer", "/oauth/authorize", "/?step=payment"]) {
    assert.ok(isSensitive(`https://shop.example${path}`), path);
  }
  for (const path of ["/mail/#inbox/42", "/profile/ann/post/3k", "/group/project/-/issues", "/t/a-topic-about-trains/7"]) {
    assert.ok(!isSensitive(`https://app.example${path}`), path);
  }
});
