// Engram readiness and Full Audit. Three children:
// - diagnostics: project readiness and the explicit Full Audit;
// - test_seam: under test, staged readiness and expired diagnostic launches
//   for registered Engram homes;
// - doctor_deadline_test_seam: under test, deadline arming for the doctor
//   process-tree fixtures.
//
// diagnostics was src/engram_readiness.rs, test_seam
// src/engram_readiness_test_seam.rs and doctor_deadline_test_seam
// src/engram_doctor_deadline_test_seam.rs.

mod diagnostics;
#[cfg(test)]
mod doctor_deadline_test_seam;
#[cfg(test)]
mod test_seam;

pub(crate) use self::diagnostics::{
    EngramAuditLimiter, EngramReadinessFailure, EngramReadinessLimiter, acquire_engram_readiness,
    full_audit_project_engram, run_engram_readiness, run_engram_readiness_within,
    validate_engram_diagnostic_identity, validate_engram_readiness,
};

#[cfg(test)]
pub(crate) use self::{diagnostics::*, doctor_deadline_test_seam::*, test_seam::*};
