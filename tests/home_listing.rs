// SPDX-FileCopyrightText: 2026 Nextcloud GmbH and Nextcloud contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The native address-book HOME listing (`PROPFIND
//! /remote.php/dav/addressbooks/users/<u>/`, Depth 0 and 1): the home node,
//! the owned and shared books, and the two app-generated collections
//! (`z-server-generated--system`, `z-app-generated--contactsinteraction--recent`)
//! modelled as fixed synthetic nodes — through the real axum router.
//!
//! Tests **skip** when PostgreSQL is unavailable.
//!
//! The l10n trees are absent in the test env, so the generated books'
//! displaynames are the English source strings (`Accounts`, `Recently
//! contacted`); localization is pinned by the parity harness against live PHP
//! and the `generated-book-l10n-fallback` deviation.

mod common;

use common::{propfind, TestEnv};
use nextcloud_dav::xml::parse::{parse_document, XNode};
use nextcloud_dav::xml::write::{NS_CARDDAV, NS_DAV, NS_OWNCLOUD};

const ALICE: &str = "alice";
const PASSWORD: &str = "app-password";
const HOME: &str = "/remote.php/dav/addressbooks/users/alice/";
const SYSTEM_TS: i64 = 1796194167;

/// A broad explicit property set, mirroring the live capture's client requests
/// so the 200/404 split per node is exercised.
const PROPS: &str = r#"<?xml version="1.0"?>
<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"
            xmlns:carddav="urn:ietf:params:xml:ns:carddav"
            xmlns:cs="http://calendarserver.org/ns/"
            xmlns:s="http://sabredav.org/ns">
  <d:prop>
    <d:resourcetype/><d:displayname/><d:owner/><d:supported-report-set/>
    <d:current-user-privilege-set/><d:sync-token/><cs:getctag/>
    <s:sync-token/><carddav:addressbook-description/>
    <carddav:max-resource-size/><carddav:supported-address-data/>
    <carddav:supported-collation-set/><oc:groups/><oc:read-only/>
    <d:getlastmodified/>
  </d:prop>
</d:propfind>"#;

macro_rules! env_or_skip {
    () => {
        match TestEnv::new().await {
            Some(env) => env,
            None => {
                eprintln!("SKIP: PostgreSQL (initdb/pg_ctl) not available on $PATH");
                return;
            }
        }
    };
}

// ---------------------------------------------------------------------------
// XML helpers
// ---------------------------------------------------------------------------

fn doc(body: &[u8]) -> XNode {
    parse_document(body)
        .unwrap_or_else(|e| panic!("not XML: {e}: {}", String::from_utf8_lossy(body)))
}

fn response<'a>(doc: &'a XNode, href: &str) -> &'a XNode {
    doc.children
        .iter()
        .find(|c| {
            c.ns == NS_DAV
                && c.local == "response"
                && c.child(NS_DAV, "href")
                    .map(|h| h.text == href)
                    .unwrap_or(false)
        })
        .unwrap_or_else(|| panic!("no response for {href}"))
}

fn hrefs(doc: &XNode) -> Vec<String> {
    doc.children
        .iter()
        .filter(|c| c.ns == NS_DAV && c.local == "response")
        .filter_map(|c| c.child(NS_DAV, "href").map(|h| h.text.clone()))
        .collect()
}

/// The `<prop>` children of a response's 200 propstat.
fn props_200(resp: &XNode) -> Vec<XNode> {
    resp.children
        .iter()
        .filter(|c| c.ns == NS_DAV && c.local == "propstat")
        .filter(|ps| {
            ps.child(NS_DAV, "status")
                .map(|s| s.text.contains("200"))
                .unwrap_or(false)
        })
        .filter_map(|ps| ps.child(NS_DAV, "prop"))
        .flat_map(|prop| prop.children.iter().cloned())
        .collect()
}

/// True when `{ns}local` is present in the 200 propstat (any value).
fn has_200(resp: &XNode, ns: &str, local: &str) -> bool {
    props_200(resp).iter().any(|c| c.ns == ns && c.local == local)
}

/// The text of `{ns}local` in the 200 propstat.
fn text_200(resp: &XNode, ns: &str, local: &str) -> String {
    props_200(resp)
        .iter()
        .find(|c| c.ns == ns && c.local == local)
        .map(|n| n.text.clone())
        .unwrap_or_else(|| panic!("missing 200 {{{ns}}}{local}"))
}

/// The child element names of a `{DAV:}supported-report-set` (200).
fn report_names(resp: &XNode) -> Vec<String> {
    let props = props_200(resp);
    let set = props
        .iter()
        .find(|c| c.ns == NS_DAV && c.local == "supported-report-set")
        .expect("supported-report-set");
    set.children
        .iter()
        .filter_map(|sr| sr.child(NS_DAV, "report"))
        .filter_map(|r| r.children.first().map(|c| c.local.clone()))
        .collect()
}

/// The privilege names of a `{DAV:}current-user-privilege-set` (200).
fn privilege_names(resp: &XNode) -> Vec<String> {
    let props = props_200(resp);
    let set = props
        .iter()
        .find(|c| c.ns == NS_DAV && c.local == "current-user-privilege-set")
        .expect("current-user-privilege-set");
    set.children
        .iter()
        .filter_map(|p| p.children.first().map(|c| c.local.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

struct Fixture {
    app: axum::Router,
}

/// Seeds: alice (owned `contacts`), a shared book from bob, the system address
/// book row, contactsinteraction enabled, and a recent contact for alice.
async fn fixture() -> Option<Fixture> {
    let env = TestEnv::new().await?;
    env.seed_user(ALICE, Some("Alice A")).await;
    env.seed_user("bob", Some("Bob Builder")).await;

    // alice's owned book.
    env.seed_addressbook(
        "principals/users/alice",
        "contacts",
        Some("Contacts"),
        None,
        1,
    )
    .await;
    // bob's book shared read-write with alice.
    let bob_book = env
        .seed_addressbook(
            "principals/users/bob",
            "bobcontacts",
            Some("Bob Contacts"),
            None,
            1,
        )
        .await;
    env.seed_share("principals/users/alice", 2, bob_book).await;

    // The system address book row (principals/system/system / system), and the
    // app config that exposes it. Left unset here => the lexicon default (true).
    env.seed_addressbook(
        "principals/system/system",
        "system",
        Some("System Book"),
        None,
        304,
    )
    .await;
    // contactsinteraction enabled instance-wide => the recent book is listed.
    env.seed_appconfig("contactsinteraction", "enabled", "yes")
        .await;
    // A recent contact for alice => getctag/getlastmodified derive from it.
    env.seed_recent_contact(ALICE, SYSTEM_TS).await;

    env.seed_token(ALICE, ALICE, PASSWORD, 1, 2).await;
    let app = env.app_shared();
    Some(Fixture { app })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn depth0_returns_only_the_home_node() {
    let f = match fixture().await {
        Some(f) => f,
        None => {
            eprintln!("SKIP: PostgreSQL not available");
            return;
        }
    };
    let resp = propfind(&f.app, HOME, ALICE, PASSWORD, "0", PROPS).await;
    assert_eq!(resp.status, 207, "depth 0 home: {}", resp.text());
    let doc = doc(&resp.body);
    // Only the home collection itself.
    assert_eq!(hrefs(&doc), vec![HOME.to_string()], "depth 0 hrefs");

    let home = response(&doc, HOME);
    // resourcetype is a bare collection (NOT a collection+addressbook).
    assert!(
        home_has_element(home, NS_DAV, "resourcetype", "collection"),
        "home resourcetype must be a collection"
    );
    assert!(
        !resourcetype_is_addressbook(home),
        "home must NOT be an addressbook"
    );
    // owner is the caller's principal.
    assert_eq!(
        owner_href(home),
        "/remote.php/dav/principals/users/alice/"
    );
    // The DAVACL + oc report set (six), and the owner's full privilege set
    // including {DAV:}all — the live capture 2026-12-08.
    let reports = report_names(home);
    assert_eq!(
        reports,
        vec![
            "expand-property",
            "principal-match",
            "principal-property-search",
            "principal-search-property-set",
            "filter-comments",
            "filter-files",
        ],
        "home supported-report-set"
    );
    let privs = privilege_names(home);
    assert!(privs.contains(&"all".to_string()), "home privs: {privs:?}");
    assert_eq!(privs.len(), 11, "home privilege count: {privs:?}");
}

#[tokio::test]
async fn depth1_lists_owned_shared_and_generated_collections() {
    let f = match fixture().await {
        Some(f) => f,
        None => {
            eprintln!("SKIP: PostgreSQL not available");
            return;
        }
    };
    let resp = propfind(&f.app, HOME, ALICE, PASSWORD, "1", PROPS).await;
    assert_eq!(resp.status, 207, "depth 1 home: {}", resp.text());
    let doc = doc(&resp.body);
    let hrefs = hrefs(&doc);

    // The home node first, then owned, then shared, then the two generated.
    assert_eq!(hrefs[0], HOME, "first response is the home: {hrefs:?}");
    assert!(
        hrefs.contains(&format!("{HOME}contacts/")),
        "owned book missing: {hrefs:?}"
    );
    assert!(
        hrefs.contains(&format!("{HOME}bobcontacts_shared_by_bob/")),
        "shared book missing: {hrefs:?}"
    );
    assert!(
        hrefs.contains(&format!("{HOME}z-server-generated--system/")),
        "system book missing: {hrefs:?}"
    );
    assert!(
        hrefs.contains(&format!("{HOME}z-app-generated--contactsinteraction--recent/")),
        "recent book missing: {hrefs:?}"
    );
    // Exactly five responses: home + owned + shared + system + recent.
    assert_eq!(hrefs.len(), 5, "home listing size: {hrefs:?}");
}

#[tokio::test]
async fn system_book_synthetic_properties() {
    let f = match fixture().await {
        Some(f) => f,
        None => {
            eprintln!("SKIP: PostgreSQL not available");
            return;
        }
    };
    let resp = propfind(&f.app, HOME, ALICE, PASSWORD, "1", PROPS).await;
    let doc = doc(&resp.body);
    let sys = response(&doc, &format!("{HOME}z-server-generated--system/"));

    // displayname is the dav-app l10n string (English source in the test env).
    assert_eq!(text_200(sys, NS_DAV, "displayname"), "Accounts");
    // owner is the SYSTEM principal, not the caller.
    assert_eq!(
        owner_href(sys),
        "/remote.php/dav/principals/system/system/"
    );
    // resourcetype is a collection AND an addressbook.
    assert!(sys_book_resourcetype(sys));
    // The synctoken drives all three sync properties (row synctoken = 304).
    assert_eq!(
        text_200(sys, NS_DAV, "sync-token"),
        "http://sabre.io/ns/sync/304"
    );
    assert_eq!(text_200(sys, "http://calendarserver.org/ns/", "getctag"), "304");
    assert_eq!(text_200(sys, "http://sabredav.org/ns", "sync-token"), "304");
    // The system book IS a sync collection (report set includes sync-collection).
    assert!(
        report_names(sys).contains(&"sync-collection".to_string()),
        "system report set: {:?}",
        report_names(sys)
    );
    // Restricted privilege set from the capture.
    let privs = privilege_names(sys);
    assert!(privs.contains(&"write-properties".to_string()), "{privs:?}");
    assert!(privs.contains(&"read".to_string()), "{privs:?}");
    assert!(!privs.contains(&"write".to_string()), "{privs:?}");
    // {oc}groups is an empty element (200), and there is NO getlastmodified.
    assert!(has_200(sys, NS_OWNCLOUD, "groups"), "system oc:groups");
    assert!(
        !has_200(sys, NS_DAV, "getlastmodified"),
        "system book must not advertise getlastmodified"
    );
}

#[tokio::test]
async fn recent_book_synthetic_properties() {
    let f = match fixture().await {
        Some(f) => f,
        None => {
            eprintln!("SKIP: PostgreSQL not available");
            return;
        }
    };
    let resp = propfind(&f.app, HOME, ALICE, PASSWORD, "1", PROPS).await;
    let doc = doc(&resp.body);
    let rec = response(
        &doc,
        &format!("{HOME}z-app-generated--contactsinteraction--recent/"),
    );

    // displayname is the contactsinteraction l10n string (English source here).
    assert_eq!(text_200(rec, NS_DAV, "displayname"), "Recently contacted");
    // owner is the CALLER's principal.
    assert_eq!(
        owner_href(rec),
        "/remote.php/dav/principals/users/alice/"
    );
    assert!(rec_book_resourcetype(rec));
    // read-only is 1.
    assert_eq!(text_200(rec, NS_OWNCLOUD, "read-only"), "1");
    // getctag is the FULL sync URL with the recent-contact timestamp.
    assert_eq!(
        text_200(rec, "http://calendarserver.org/ns/", "getctag"),
        format!("http://sabre.io/ns/sync/{SYSTEM_TS}")
    );
    // getlastmodified is present (derives from the same timestamp).
    assert!(has_200(rec, NS_DAV, "getlastmodified"), "recent getlastmodified");
    // NOT a sync collection: no {DAV:}sync-token, no sync-collection report.
    assert!(
        !has_200(rec, NS_DAV, "sync-token"),
        "recent book must not advertise sync-token"
    );
    assert!(
        !report_names(rec).contains(&"sync-collection".to_string()),
        "recent report set: {:?}",
        report_names(rec)
    );
    // Restricted privilege set from the capture (unbind + read).
    let privs = privilege_names(rec);
    assert!(privs.contains(&"unbind".to_string()), "{privs:?}");
    assert!(privs.contains(&"read".to_string()), "{privs:?}");
}

#[tokio::test]
async fn recent_book_is_gated_on_contactsinteraction_enabled() {
    let env = env_or_skip!();
    env.seed_user(ALICE, Some("Alice A")).await;
    env.seed_addressbook("principals/users/alice", "contacts", Some("C"), None, 1)
        .await;
    env.seed_addressbook("principals/system/system", "system", Some("S"), None, 304)
        .await;
    env.seed_recent_contact(ALICE, SYSTEM_TS).await;
    // contactsinteraction NOT enabled => the recent book must be absent, but
    // the system book (exposed by default) still appears.
    env.seed_token(ALICE, ALICE, PASSWORD, 1, 2).await;
    let app = env.app_shared();

    let resp = propfind(&app, HOME, ALICE, PASSWORD, "1", PROPS).await;
    assert_eq!(resp.status, 207);
    let doc = doc(&resp.body);
    let hrefs = hrefs(&doc);
    assert!(
        !hrefs
            .iter()
            .any(|h| h.contains("contactsinteraction--recent")),
        "recent book must be gated off: {hrefs:?}"
    );
    assert!(
        hrefs.iter().any(|h| h.contains("z-server-generated--system")),
        "system book should still be listed: {hrefs:?}"
    );
}

#[tokio::test]
async fn recent_book_listed_under_group_restricted_enablement() {
    // PHP's gate is app-level, not user-level: `PluginManager::populate()`
    // iterates `AppManager::getEnabledApps()` — every app whose `enabled`
    // app-config exists and is not 'no' — and never consults
    // `checkAppForUser()`. A group-restricted value (a JSON group list)
    // therefore still lists the recent book for EVERY user, and the sidecar
    // matches that (the former `contactsinteraction-group-enablement`
    // deviation is retired: the two now agree in every case).
    let env = env_or_skip!();
    env.seed_user(ALICE, Some("Alice A")).await;
    env.seed_addressbook("principals/users/alice", "contacts", Some("C"), None, 1)
        .await;
    env.seed_addressbook("principals/system/system", "system", Some("S"), None, 304)
        .await;
    env.seed_recent_contact(ALICE, SYSTEM_TS).await;
    env.seed_appconfig("contactsinteraction", "enabled", "[\"team\"]")
        .await;
    env.seed_token(ALICE, ALICE, PASSWORD, 1, 2).await;
    let app = env.app_shared();

    let resp = propfind(&app, HOME, ALICE, PASSWORD, "1", PROPS).await;
    assert_eq!(resp.status, 207);
    let doc_group = doc(&resp.body);
    assert!(
        hrefs(&doc_group)
            .iter()
            .any(|h| h.contains("contactsinteraction--recent")),
        "group-restricted enablement must still list the recent book: {:?}",
        hrefs(&doc_group)
    );

    // An explicit 'no' is the only disabling value: the book disappears.
    let env2 = env_or_skip!();
    env2.seed_user(ALICE, Some("Alice A")).await;
    env2.seed_addressbook("principals/users/alice", "contacts", Some("C"), None, 1)
        .await;
    env2.seed_appconfig("contactsinteraction", "enabled", "no").await;
    env2.seed_token(ALICE, ALICE, PASSWORD, 1, 2).await;
    let app2 = env2.app_shared();
    let resp2 = propfind(&app2, HOME, ALICE, PASSWORD, "1", PROPS).await;
    assert_eq!(resp2.status, 207);
    let doc_disabled = doc(&resp2.body);
    assert!(
        !hrefs(&doc_disabled)
            .iter()
            .any(|h| h.contains("contactsinteraction--recent")),
        "enabled='no' must gate the recent book off: {:?}",
        hrefs(&doc_disabled)
    );
}

#[tokio::test]
async fn system_book_is_gated_on_exposed_config_and_row() {
    let env = env_or_skip!();
    env.seed_user(ALICE, Some("Alice A")).await;
    env.seed_addressbook("principals/users/alice", "contacts", Some("C"), None, 1)
        .await;
    env.seed_token(ALICE, ALICE, PASSWORD, 1, 2).await;

    // Case 1: exposed config explicitly false => no system book (even though a
    // row exists).
    env.seed_addressbook("principals/system/system", "system", Some("S"), None, 304)
        .await;
    env.seed_appconfig("dav", "system_addressbook_exposed", "no")
        .await;
    let app = env.app_shared();
    let resp = propfind(&app, HOME, ALICE, PASSWORD, "1", PROPS).await;
    let d1 = doc(&resp.body);
    assert!(
        !hrefs(&d1)
            .iter()
            .any(|h| h.contains("z-server-generated--system")),
        "system book must be gated off by config"
    );

    // Case 2: config exposed (default) but NO system row => still no system
    // book (PHP's getAddressBooksByUri returns null).
    let env2 = env_or_skip!();
    env2.seed_user(ALICE, Some("Alice A")).await;
    env2.seed_addressbook("principals/users/alice", "contacts", Some("C"), None, 1)
        .await;
    // no system row seeded; system_addressbook_exposed left unset => default true
    env2.seed_token(ALICE, ALICE, PASSWORD, 1, 2).await;
    let app2 = env2.app_shared();
    let resp2 = propfind(&app2, HOME, ALICE, PASSWORD, "1", PROPS).await;
    let doc2 = doc(&resp2.body);
    assert!(
        !hrefs(&doc2)
            .iter()
            .any(|h| h.contains("z-server-generated--system")),
        "system book must be absent without its row: {:?}",
        hrefs(&doc2)
    );
}

#[tokio::test]
async fn recent_book_getctag_is_the_max_last_contact() {
    // PHP's formula, verified at v34.0.6 (AddressBook.php:129-136 over
    // RecentContactMapper.php:86-104 on a notnull column): the ctag is
    // `http://sabre.io/ns/sync/<max(last_contact)>`, and `0` when the table
    // is empty. The sidecar's max() must pick the NEWEST of several contacts;
    // an empty table falls back to `.../sync/0` with no getlastmodified
    // (Sabre's CorePlugin.php:748-753 emits nothing for a null
    // getLastModified()).
    let env = env_or_skip!();
    env.seed_user(ALICE, Some("Alice A")).await;
    env.seed_addressbook("principals/users/alice", "contacts", Some("C"), None, 1)
        .await;
    env.seed_appconfig("contactsinteraction", "enabled", "yes").await;
    env.seed_recent_contact(ALICE, SYSTEM_TS - 1000).await; // older
    env.seed_recent_contact(ALICE, SYSTEM_TS).await; // newer — the max
    env.seed_token(ALICE, ALICE, PASSWORD, 1, 2).await;
    let app = env.app_shared();

    let resp = propfind(&app, HOME, ALICE, PASSWORD, "1", PROPS).await;
    assert_eq!(resp.status, 207);
    let doc_max = doc(&resp.body);
    let rec = response(
        &doc_max,
        &format!("{HOME}z-app-generated--contactsinteraction--recent/"),
    );
    assert_eq!(
        text_200(rec, "http://calendarserver.org/ns/", "getctag"),
        format!("http://sabre.io/ns/sync/{SYSTEM_TS}")
    );
    assert!(has_200(rec, NS_DAV, "getlastmodified"));

    // Empty table: the ctag falls back to `.../sync/0` and there is no
    // getlastmodified.
    let env2 = env_or_skip!();
    env2.seed_user(ALICE, Some("Alice A")).await;
    env2.seed_addressbook("principals/users/alice", "contacts", Some("C"), None, 1)
        .await;
    env2.seed_appconfig("contactsinteraction", "enabled", "yes").await;
    // No recent contact seeded.
    env2.seed_token(ALICE, ALICE, PASSWORD, 1, 2).await;
    let app2 = env2.app_shared();
    let resp2 = propfind(&app2, HOME, ALICE, PASSWORD, "1", PROPS).await;
    assert_eq!(resp2.status, 207);
    let doc_empty = doc(&resp2.body);
    let rec2 = response(
        &doc_empty,
        &format!("{HOME}z-app-generated--contactsinteraction--recent/"),
    );
    assert_eq!(
        text_200(rec2, "http://calendarserver.org/ns/", "getctag"),
        "http://sabre.io/ns/sync/0"
    );
    assert!(
        !has_200(rec2, NS_DAV, "getlastmodified"),
        "an empty recent table must not advertise getlastmodified"
    );
}

#[tokio::test]
async fn home_delegates_when_a_dependency_table_is_broken() {
    // A broken or missing `oc_recent_contact` table must not 500 the whole
    // home listing, and must not produce a silently short listing that
    // quietly omits the recent book: the home handler's fail-safe posture is
    // to delegate the entire listing (501) so nginx replays it to PHP.
    let env = env_or_skip!();
    env.seed_user(ALICE, Some("Alice A")).await;
    env.seed_addressbook("principals/users/alice", "contacts", Some("C"), None, 1)
        .await;
    env.seed_addressbook("principals/system/system", "system", Some("S"), None, 304)
        .await;
    env.seed_appconfig("contactsinteraction", "enabled", "yes").await;
    env.seed_recent_contact(ALICE, SYSTEM_TS).await;
    env.seed_token(ALICE, ALICE, PASSWORD, 1, 2).await;
    let app = env.app_shared();

    // Sanity: with the table intact the listing is native and complete
    // (home + owned book + system book + recent book).
    let resp = propfind(&app, HOME, ALICE, PASSWORD, "1", PROPS).await;
    assert_eq!(resp.status, 207, "healthy listing: {}", resp.text());
    let hrefs = hrefs(&doc(&resp.body));
    assert_eq!(hrefs.len(), 4, "healthy listing hrefs: {hrefs:?}");
    assert!(hrefs.iter().any(|h| h.contains("contactsinteraction--recent")));

    // Break the dependency the way a failed migration or a dropped table
    // would.
    sqlx::query("DROP TABLE oc_recent_contact")
        .execute(env.pool())
        .await
        .unwrap();

    let resp = propfind(&app, HOME, ALICE, PASSWORD, "1", PROPS).await;
    assert_eq!(
        resp.status,
        501,
        "a broken dependency must delegate (501), not 500 and not a partial 207: {}",
        resp.text()
    );
}

#[tokio::test]
async fn depth_header_parity_with_sabre() {
    // Sabre's `Server::getHTTPDepth(1)` (CorePlugin.php:321, Server.php:590-609)
    // with Nextcloud's depth-infinity enabled (Connector/Sabre/Server.php:54):
    // absent or garbage is the default 1; 0 and 1 are served natively; any
    // digit ≥ 2 or `infinity` is delegated (501) rather than answered with a
    // silently short 207.
    let f = match fixture().await {
        Some(f) => f,
        None => {
            eprintln!("SKIP: PostgreSQL not available");
            return;
        }
    };
    let body = r#"<d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/></d:prop></d:propfind>"#;

    // The six adjudicated input classes, each with its expected answer.
    let cases: [(&str, u16, Option<usize>); 6] = [
        ("", 207, Some(5)),          // absent → Sabre default 1 → full listing
        ("0", 207, Some(1)),         // home node only
        ("1", 207, Some(5)),         // home + children
        ("2", 501, None),            // deeper than modelled → delegate
        ("infinity", 501, None),     // full recursion → delegate
        ("bogus", 207, Some(5)),     // garbage → Sabre default 1
    ];
    for (depth, status, href_count) in cases {
        let resp = propfind(&f.app, HOME, ALICE, PASSWORD, depth, body).await;
        assert_eq!(resp.status, status, "Depth: {depth:?}");
        if let Some(count) = href_count {
            let doc = doc(&resp.body);
            assert_eq!(hrefs(&doc).len(), count, "Depth: {depth:?}");
        }
    }
}

#[tokio::test]
async fn home_listing_works_without_trailing_slash() {
    let f = match fixture().await {
        Some(f) => f,
        None => {
            eprintln!("SKIP: PostgreSQL not available");
            return;
        }
    };
    // The no-trailing-slash form must produce the same listing.
    let resp = propfind(
        &f.app,
        "/remote.php/dav/addressbooks/users/alice",
        ALICE,
        PASSWORD,
        "1",
        PROPS,
    )
    .await;
    assert_eq!(resp.status, 207, "{}", resp.text());
    let doc = doc(&resp.body);
    let hrefs = hrefs(&doc);
    assert_eq!(hrefs.len(), 5, "no-trailing-slash listing: {hrefs:?}");
    assert!(hrefs.contains(&format!("{HOME}z-app-generated--contactsinteraction--recent/")));
}

// ---------------------------------------------------------------------------
// Small resourcetype / owner helpers
// ---------------------------------------------------------------------------

fn home_has_element(resp: &XNode, ns: &str, local: &str, child: &str) -> bool {
    props_200(resp)
        .iter()
        .find(|c| c.ns == ns && c.local == local)
        .map(|prop| {
            prop.children
                .iter()
                .any(|ch| ch.ns == ns && ch.local == child)
        })
        .unwrap_or(false)
}

fn sys_book_resourcetype(resp: &XNode) -> bool {
    resourcetype_is_addressbook(resp)
}

fn rec_book_resourcetype(resp: &XNode) -> bool {
    resourcetype_is_addressbook(resp)
}

fn resourcetype_is_addressbook(resp: &XNode) -> bool {
    let props = props_200(resp);
    let rt = props
        .iter()
        .find(|c| c.ns == NS_DAV && c.local == "resourcetype");
    match rt {
        Some(prop) => {
            let has_collection = prop
                .children
                .iter()
                .any(|c| c.ns == NS_DAV && c.local == "collection");
            let has_addressbook = prop
                .children
                .iter()
                .any(|c| c.ns == NS_CARDDAV && c.local == "addressbook");
            has_collection && has_addressbook
        }
        None => false,
    }
}

fn owner_href(resp: &XNode) -> String {
    let props = props_200(resp);
    let owner = props
        .iter()
        .find(|c| c.ns == NS_DAV && c.local == "owner")
        .expect("owner property");
    // <d:owner><d:href>…</d:href></d:owner>: the href child carries the text.
    owner
        .children
        .first()
        .map(|href| href.text.clone())
        .unwrap_or_default()
}