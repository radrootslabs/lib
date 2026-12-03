//! Verify delivery policy continuity and the original per-target attempt budget.
use super::{super::observe_tests::installed_delivery_fixture, *};
use crate::session::{HostFuture, command::CommandIo};
use alloc::{string::String, vec};
use radroots_domain::PublicKey;
use radroots_protocol::nip59::CapturedDmRoute;
use radroots_storage::{
    command::{DeliveryObservationKind, PrivateEnvelopeCandidate},
    inventory::{StockDeliverySummary, StockDeliveryTargetProgress},
};
use radroots_transport::{
    DeliveryReceipt, SinkFailure,
    policy::{SatisfactionClass, SatisfactionPolicy, TargetPolicy},
    sink::DeliveryRequest,
    target::Target,
};

struct FixedRoute {
    recipient: PublicKey,
    allowed: TargetSet,
}

impl CommandIo for FixedRoute {
    fn enabled(&self) -> bool {
        true
    }
    fn now(&self) -> Result<UnixSeconds, OperationError> {
        panic!("planning cannot consult the clock")
    }
    fn seal_time(&self, _: UnixSeconds) -> Result<UnixSeconds, OperationError> {
        panic!("planning cannot seal a new record")
    }
    fn route(
        &self,
        _: PublicKey,
        _: NonZeroU64,
    ) -> HostFuture<'_, Result<CapturedDmRoute, OperationError>> {
        panic!("planning must use the original captured route")
    }
    fn targets(&self, route: &CapturedDmRoute) -> Result<TargetSet, OperationError> {
        assert_eq!(route.participant(), self.recipient);
        Ok(self.allowed.clone())
    }
    fn publication_policy(&self) -> SatisfactionPolicy {
        SatisfactionPolicy::new(SatisfactionClass::Accepted, TargetPolicy::any())
    }
    fn private_envelope(
        &self,
        _: PublicKey,
        _: &str,
    ) -> Result<PrivateEnvelopeCandidate, OperationError> {
        panic!("planning cannot wrap a record")
    }
    fn delivery_id(&self) -> Result<String, OperationError> {
        panic!("planning cannot allocate an attempt")
    }
    fn publish(
        &self,
        _: DeliveryRequest,
        _: TargetSet,
    ) -> HostFuture<'_, Result<DeliveryReceipt, SinkFailure>> {
        panic!("planning cannot dispatch a record")
    }
}

#[test]
fn original_stock_delivery_plan_keeps_criterion_and_excludes_accepted_or_exhausted_targets() {
    let (_, signing_plan, request, source) = installed_delivery_fixture();
    let route = signing_plan
        .routes()
        .iter()
        .find(|route| route.participant() == source.recipient())
        .unwrap();
    let targets = TargetSet::new(vec![
        Target::nostr_relay("wss://one.example").unwrap(),
        Target::nostr_relay("wss://two.example").unwrap(),
        Target::nostr_relay("wss://three.example").unwrap(),
    ])
    .unwrap();
    let runtime = CommandRuntime::new(Shared::new(FixedRoute {
        recipient: source.recipient(),
        allowed: targets.clone(),
    }));
    let first = StockDeliverySummary::from_store_report(
        &request,
        Some(source),
        None,
        0,
        vec![],
        source.checkpoint(),
    )
    .unwrap();
    let plan = runtime
        .stock_delivery_plan(&first, route, &RunMode::Command)
        .unwrap()
        .unwrap();
    assert_eq!(plan.targets, targets);
    assert_eq!(plan.selected, targets);
    assert!(plan.policy.targets().is_any());

    let intent = DeliveryIntent::new(
        &"a".repeat(64),
        source.event_id(),
        &targets,
        &SatisfactionPolicy::new(SatisfactionClass::Accepted, TargetPolicy::all()),
        NonZeroU64::new(300_000).unwrap(),
    )
    .unwrap();
    let summary = |remaining_attempts, all_accepted| {
        let progress = targets
            .targets()
            .iter()
            .zip([
                (1, true),
                (12, all_accepted),
                (remaining_attempts, all_accepted),
            ])
            .map(|(target, (attempts, accepted))| {
                StockDeliveryTargetProgress::from_store_report(
                    target.fingerprint().clone(),
                    attempts,
                    accepted,
                    Some(if accepted {
                        DeliveryObservationKind::Accepted
                    } else {
                        DeliveryObservationKind::Disconnected
                    }),
                    None,
                )
                .unwrap()
            })
            .collect();
        StockDeliverySummary::from_store_report(
            &request,
            Some(source),
            Some(intent.clone()),
            12,
            progress,
            source.checkpoint(),
        )
        .unwrap()
    };
    let retained = summary(1, false);
    assert!(
        runtime
            .stock_delivery_plan(&retained, route, &RunMode::Command)
            .unwrap()
            .is_none()
    );
    let plan = runtime
        .stock_delivery_plan(&retained, route, &RunMode::Resume)
        .unwrap()
        .unwrap();
    assert_eq!(plan.targets, targets);
    assert_eq!(plan.selected.targets(), &targets.targets()[2..]);
    assert_eq!(&plan.policy, intent.policy());
    for state in [summary(12, false), summary(1, true)] {
        assert!(
            runtime
                .stock_delivery_plan(&state, route, &RunMode::Resume)
                .unwrap()
                .is_none()
        );
    }

    let narrowed = CommandRuntime::new(Shared::new(FixedRoute {
        recipient: source.recipient(),
        allowed: TargetSet::new(targets.targets()[1..].to_vec()).unwrap(),
    }));
    assert!(matches!(
        narrowed.stock_delivery_plan(&retained, route, &RunMode::Resume),
        Err(OperationError::UnverifiedApproval),
    ));
}
