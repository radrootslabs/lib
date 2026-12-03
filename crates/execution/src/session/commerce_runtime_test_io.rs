//! Controlled route policy for stock acceptance tests that perform no dispatch.
use crate::session::{HostFuture, command::CommandIo};
use alloc::string::String;
use core::num::NonZeroU64;
use radroots_domain::{PublicKey, UnixSeconds};
use radroots_protocol::nip59::CapturedDmRoute;
use radroots_storage::command::{OperationError, PrivateEnvelopeCandidate};
use radroots_transport::{
    DeliveryReceipt, SinkFailure, TargetSet,
    policy::{SatisfactionClass, SatisfactionPolicy, TargetPolicy},
    sink::DeliveryRequest,
};

#[cfg(test)]
pub(in crate::session::commerce::run) struct FixedRoute {
    pub online: bool,
    pub now: Option<UnixSeconds>,
    pub recipient: PublicKey,
    pub allowed: TargetSet,
}

#[cfg(test)]
impl CommandIo for FixedRoute {
    fn enabled(&self) -> bool {
        self.online
    }
    fn now(&self) -> Result<UnixSeconds, OperationError> {
        Ok(self.now.expect("this test path cannot consult the clock"))
    }
    fn seal_time(&self, _: UnixSeconds) -> Result<UnixSeconds, OperationError> {
        panic!("this test path cannot seal a new record")
    }
    fn route(
        &self,
        _: PublicKey,
        _: NonZeroU64,
    ) -> HostFuture<'_, Result<CapturedDmRoute, OperationError>> {
        panic!("this test path cannot resolve a new route")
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
        panic!("this test path cannot wrap a record")
    }
    fn delivery_id(&self) -> Result<String, OperationError> {
        panic!("this test path cannot allocate an attempt")
    }
    fn publish(
        &self,
        _: DeliveryRequest,
        _: TargetSet,
    ) -> HostFuture<'_, Result<DeliveryReceipt, SinkFailure>> {
        panic!("this test path cannot dispatch a record")
    }
}
