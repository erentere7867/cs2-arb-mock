//! Frames captured from the live Skinport sale feed (CS2, USD) on 2026-11-29, with the
//! seller `steamid` overwritten; everything else is as received.

use std::time::Duration;

use chrono::{TimeZone, Utc};
use cs2_arb_core::{Money, Platform};
use cs2_arb_markets::skinport_feed::{
    connect_packet, decode_binary, decode_text, join_packet, sold_prints, Frame, SaleFeedConfig,
};
use rmpv::Value;

const SOLD: &[u8] = include_bytes!("fixtures/skinport_feed_sold.msgpack");
const SOLD_WITH_LOCK: &[u8] = include_bytes!("fixtures/skinport_feed_sold_lock.msgpack");
const LISTED: &[u8] = include_bytes!("fixtures/skinport_feed_listed.msgpack");

fn payload(frame: &[u8]) -> Value {
    match decode_binary(frame).unwrap() {
        Frame::Event { name, payload } => {
            assert_eq!(name, "saleFeed");
            payload
        }
        other => panic!("expected a saleFeed event, got {other:?}"),
    }
}

#[test]
fn sold_frames_become_skinport_prints_stamped_with_the_receive_time() {
    let received_at = Utc.with_ymd_and_hms(2026, 11, 29, 12, 21, 0).unwrap();
    let prints = sold_prints(&payload(SOLD), 730, received_at);
    assert_eq!(prints.len(), 1);
    let print = &prints[0];
    assert_eq!(print.platform, Platform::Skinport);
    assert_eq!(print.app_id, 730);
    assert_eq!(print.product_id, 62039930);
    assert_eq!(print.sale_id(), "62039930");
    assert_eq!(print.asset_id, Some(735680639));
    assert_eq!(
        print.market_hash_name,
        "Glock-18 | Water Elemental (Minimal Wear)"
    );
    assert_eq!(print.price, Money(1659));
    assert_eq!(print.float_value, Some(0.10329829156398773));
    assert_eq!(print.received_at, received_at);

    // `lock` arrives as a msgpack extension (a packed date); it must not break decoding.
    let locked = sold_prints(&payload(SOLD_WITH_LOCK), 730, received_at);
    assert_eq!(locked.len(), 1);
    assert_eq!(locked[0].product_id, 62158927);
    assert_eq!(locked[0].price, Money(3746));
    assert_eq!(
        locked[0].market_hash_name,
        "★ Driver Gloves | Queen Jaguar (Field-Tested)"
    );
}

#[test]
fn listings_and_other_apps_are_not_prints() {
    let now = Utc::now();
    assert!(sold_prints(&payload(LISTED), 730, now).is_empty());
    assert!(sold_prints(&payload(SOLD), 252490, now).is_empty());
}

#[test]
fn handshake_frames_decode_and_join_packets_round_trip() {
    assert_eq!(
        decode_text(r#"0{"sid":"x","upgrades":[],"pingInterval":15000,"pingTimeout":30000,"maxPayload":1000000}"#)
            .unwrap(),
        Frame::Open {
            ping_interval: Duration::from_secs(15),
            ping_timeout: Duration::from_secs(30),
        }
    );
    assert_eq!(decode_text("2").unwrap(), Frame::Ping);
    assert_eq!(decode_binary(&connect_packet()).unwrap(), Frame::Connected);
    match decode_binary(&join_packet(252490)).unwrap() {
        Frame::Event { name, payload } => {
            assert_eq!(name, "saleFeedJoin");
            assert_eq!(
                payload.to_string(),
                r#"{"currency": "USD", "locale": "en", "appid": 252490}"#
            );
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn reconnect_backoff_doubles_up_to_the_cap_with_bounded_jitter() {
    let config = SaleFeedConfig::new(730);
    assert_eq!(config.backoff(1, 0.0), Duration::from_secs(1));
    assert_eq!(config.backoff(4, 0.0), Duration::from_secs(8));
    assert_eq!(config.backoff(40, 0.0), Duration::from_secs(300));
    assert_eq!(config.backoff(40, 1.0), Duration::from_secs(375));
}
