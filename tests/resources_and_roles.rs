//! Contract tests for `StorageReservation`, `SourceAccess`/`NativeBound`,
//! strict `InputRequest::Range`, and multi-provider typed roles on `CodecSet`.

use std::num::NonZeroUsize;
use std::sync::Arc;

use zencodec::advanced::{FactoryRole, NamedFactory, RegistrationError, RegistrationId};
use zencodec::decode::{DecodePolicy, Input, InputRequest};
use zencodec::encode::EncodePolicy;
use zencodec::source::{AccessPattern, Acquisition, ByteOffer, NativeBound, SourceAccess};
use zencodec::storage::{BudgetError, StorageBudget};
use zencodec::{CodecSet, ResourceLimits, SharedPulse};

#[test]
fn storage_reserve_backing_enforces_caps_and_releases_on_drop() {
    let budget = StorageBudget::new(1024, 3);
    let r1 = budget
        .reserve_backing(600, NonZeroUsize::new(2).unwrap())
        .unwrap();
    assert_eq!(r1.reserved_bytes(), 600);
    assert_eq!(r1.reserved_objects(), 2);
    assert_eq!(budget.reserved_bytes(), 600);
    assert_eq!(budget.reserved_objects(), 2);

    // Exceeding byte cap fails without charging.
    let err = budget
        .reserve_backing(500, NonZeroUsize::new(1).unwrap())
        .unwrap_err();
    assert!(matches!(err, BudgetError::Bytes { .. }));
    assert_eq!(budget.reserved_bytes(), 600);
    assert_eq!(budget.reserved_objects(), 2);

    // Exceeding object cap fails without charging.
    let err = budget
        .reserve_backing(100, NonZeroUsize::new(2).unwrap())
        .unwrap_err();
    assert!(matches!(err, BudgetError::Objects { .. }));
    assert_eq!(budget.reserved_bytes(), 600);
    assert_eq!(budget.reserved_objects(), 2);

    // Remaining exact headroom succeeds.
    let r2 = budget
        .reserve_backing(424, NonZeroUsize::new(1).unwrap())
        .unwrap();
    assert_eq!(budget.reserved_bytes(), 1024);
    assert_eq!(budget.reserved_objects(), 3);

    drop(r1);
    assert_eq!(budget.reserved_bytes(), 424);
    assert_eq!(budget.reserved_objects(), 1);

    drop(r2);
    assert_eq!(budget.reserved_bytes(), 0);
    assert_eq!(budget.reserved_objects(), 0);
}

#[test]
fn source_access_native_bound_and_strict_range_eof() {
    let borrowed = SourceAccess::borrowed(128);
    assert_eq!(borrowed.acquisition, Acquisition::Borrowed);
    assert!(borrowed.immutable);
    assert!(borrowed.satisfies(AccessPattern::RandomAccess));
    assert!(borrowed.satisfies(AccessPattern::Sequential));

    let forward = SourceAccess::forward_stream();
    assert_eq!(forward.acquisition, Acquisition::ForwardStream);
    assert!(forward.satisfies(AccessPattern::Sequential));
    assert!(!forward.satisfies(AccessPattern::RandomAccess));
    assert!(!forward.satisfies(AccessPattern::BoundedBacktrack { window_bytes: 16 }));

    let offer = ByteOffer::new(10, 20, Some(100));
    assert_eq!(
        (offer.offset, offer.len, offer.total_len),
        (10, 20, Some(100))
    );

    assert_eq!(NativeBound::Exact(64u64).known(), Some(64));
    assert_eq!(NativeBound::UpperBound(128u64).known(), Some(128));
    assert_eq!(NativeBound::<u64>::Unknown.known(), None);
    assert!(NativeBound::<u64>::Unknown.is_unknown());

    // Exact InputRequest::Range MUST NOT match a short slice even when total_len reaches EOF.
    let req = InputRequest::range(10, 8);
    let short_at_eof = Input::new(10, &[1, 2, 3, 4]).with_total_len(14);
    assert!(
        !req.is_satisfied_by(&short_at_eof),
        "short slice at EOF must not satisfy exact Range(10, 8)"
    );
    let full = Input::new(10, &[1, 2, 3, 4, 5, 6, 7, 8]).with_total_len(18);
    assert!(req.is_satisfied_by(&full));
}

#[test]
fn registration_id_validation() {
    assert!(RegistrationId::new("org.imazen.jpeg.zenjpeg").is_ok());
    assert!(RegistrationId::new("a1.b_2.c-3").is_ok());
    assert!(RegistrationId::new("x").is_ok());
    assert!(RegistrationId::new(&"a".repeat(128)).is_ok());

    for bad in [
        "",
        ".leading",
        "trailing.",
        "double..dot",
        "Upper.case",
        "bad.-dash",
        "bad._under",
        "space in.id",
        "slash/id",
        &"a".repeat(129),
    ] {
        assert_eq!(
            RegistrationId::new(bad),
            Err(RegistrationError::InvalidId),
            "should reject `{bad}`"
        );
    }
}

enum AlphaRole {}
impl FactoryRole for AlphaRole {
    type Key = (&'static str, &'static str);
    type Factory = dyn Fn() -> &'static str + Send + Sync;
}

enum CustomRole {}
impl FactoryRole for CustomRole {
    type Key = &'static str;
    type Factory = dyn Fn() -> u32 + Send + Sync;
}

#[test]
fn codec_set_multi_provider_roles_dedup_keys_and_operation_defaults_flag() {
    let mut set = CodecSet::new();
    assert!(!set.has_operation_defaults());
    assert!(
        set.clone()
            .with_limits(ResourceLimits::none())
            .has_operation_defaults()
    );
    assert!(
        set.clone()
            .with_pulse(SharedPulse::default())
            .has_operation_defaults()
    );
    assert!(
        set.clone()
            .with_decode_policy(DecodePolicy::none())
            .has_operation_defaults()
    );
    assert!(
        set.clone()
            .with_encode_policy(EncodePolicy::none())
            .has_operation_defaults()
    );

    let f1 = NamedFactory::<AlphaRole>::try_new(
        "org.imazen.jpeg.lossless_a",
        "0.1.0",
        Arc::new(|| "a"),
    )
    .unwrap();
    let f2 = NamedFactory::<AlphaRole>::try_new(
        "org.imazen.jpeg.lossless_b",
        "0.2.0",
        Arc::new(|| "b"),
    )
    .unwrap();
    let dup = NamedFactory::<AlphaRole>::try_new(
        "org.imazen.jpeg.lossless_a",
        "0.3.0",
        Arc::new(|| "dup"),
    )
    .unwrap();

    // Empty keys rejected.
    assert_eq!(
        set.clone()
            .with_role::<AlphaRole>(core::iter::empty(), f1.clone())
            .unwrap_err(),
        RegistrationError::EmptyKeys
    );

    // Repeated keys in a single registration are deduplicated.
    set = set
        .with_role::<AlphaRole>([("jpeg", "jpeg"), ("jpeg", "jpeg")], f1)
        .unwrap()
        .with_role::<AlphaRole>([("jpeg", "jpeg")], f2)
        .unwrap();

    // Duplicate ID in the same role rejected.
    let err = set
        .clone()
        .with_role::<AlphaRole>([("png", "png")], dup)
        .unwrap_err();
    assert!(
        matches!(err, RegistrationError::DuplicateId(id) if id.as_str() == "org.imazen.jpeg.lossless_a")
    );

    // Lookup returns both providers once each in deterministic registration order.
    let hits: Vec<_> = set.factories::<AlphaRole>(&("jpeg", "jpeg")).collect();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].id.as_str(), "org.imazen.jpeg.lossless_a");
    assert_eq!((hits[0].factory)(), "a");
    assert_eq!(hits[1].id.as_str(), "org.imazen.jpeg.lossless_b");
    assert_eq!((hits[1].factory)(), "b");

    // Same RegistrationId in a different role is allowed (role-scoped uniqueness).
    let custom = NamedFactory::<CustomRole>::try_new(
        "org.imazen.jpeg.lossless_a",
        "1.0.0",
        Arc::new(|| 42u32),
    )
    .unwrap();
    set = set.with_role::<CustomRole>(["key"], custom).unwrap();
    let custom_hits: Vec<_> = set.factories::<CustomRole>(&"key").collect();
    assert_eq!(custom_hits.len(), 1);
    assert_eq!((custom_hits[0].factory)(), 42);
}
