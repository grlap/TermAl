// The limit on the threads of one host that take source bases at once, and
// the result type of the capture that tests install in place of the owner's.

#[cfg(test)]
use crate::engram::host_adapter::EngramExecutionSourceBasis;
#[cfg(test)]
use crate::host_reads::source_capture::SourceBasisRefusal;

#[cfg(test)]
pub(crate) type EngramSourceCapture =
    std::result::Result<Option<EngramExecutionSourceBasis>, SourceBasisRefusal>;

/// At most this many threads of one host take turn source bases at once,
/// healthy and abandoned alike. A capture past it counts as not taken.
pub(crate) const ENGRAM_TURN_BASIS_CAPTURE_LIMIT: usize = 32;
