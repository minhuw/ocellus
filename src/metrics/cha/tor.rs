//! ICX and SPR/EMR share TOR transaction masks. The default transaction
//! order and counter assignments live in `icx_spr`.

use super::{ChaRequestSource, ChaTransactionLabel, ChaTransactionResult};

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Transaction {
    IaClFlush,
    IaDrd,
    IaItoM,
    IaRfo,
    IaSpecItoM,
    IaWbMtoI,
    IoClFlush,
    IoItoM,
    IoItoMCacheNear,
    IoPciRdCur,
    IoWbMtoI,
}

impl Transaction {
    pub(super) const fn label(self) -> ChaTransactionLabel {
        match self {
            Self::IaClFlush => ChaTransactionLabel::new("ia_clflush"),
            Self::IaDrd => ChaTransactionLabel::new("ia_drd"),
            Self::IaItoM => ChaTransactionLabel::new("ia_itom"),
            Self::IaRfo => ChaTransactionLabel::new("ia_rfo"),
            Self::IaSpecItoM => ChaTransactionLabel::new("ia_specitom"),
            Self::IaWbMtoI => ChaTransactionLabel::new("ia_wbmtoi"),
            Self::IoClFlush => ChaTransactionLabel::new("io_clflush"),
            Self::IoItoM => ChaTransactionLabel::new("io_itom"),
            Self::IoItoMCacheNear => ChaTransactionLabel::new("io_itomcachenear"),
            Self::IoPciRdCur => ChaTransactionLabel::new("io_pcirdcur"),
            Self::IoWbMtoI => ChaTransactionLabel::new("io_wbmtoi"),
        }
    }

    pub(super) const fn tor_spec(self, result: ChaTransactionResult) -> TorSpec {
        use ChaRequestSource::{Ia, Io};
        let (source, request) = match self {
            Self::IaClFlush => (Ia, Request::ClFlush),
            Self::IaDrd => (Ia, Request::Drd),
            Self::IaItoM => (Ia, Request::ItoM),
            Self::IaRfo => (Ia, Request::Rfo),
            Self::IaSpecItoM => (Ia, Request::SpecItoM),
            Self::IaWbMtoI => (Ia, Request::WbMtoI),
            Self::IoClFlush => (Io, Request::ClFlush),
            Self::IoItoM => (Io, Request::ItoM),
            Self::IoItoMCacheNear => (Io, Request::ItoMCacheNear),
            Self::IoPciRdCur => (Io, Request::PciRdCur),
            Self::IoWbMtoI => (Io, Request::WbMtoI),
        };
        TorSpec {
            umask: source.tor_umask(),
            umask_ext: request.umask_ext(source, result),
        }
    }
}

impl From<Transaction> for ChaTransactionLabel {
    fn from(transaction: Transaction) -> Self {
        transaction.label()
    }
}

pub(super) struct TorSpec {
    pub(super) umask: u8,
    pub(super) umask_ext: u32,
}

#[repr(u16)]
#[derive(Clone, Copy)]
pub(super) enum Request {
    ClFlush = 0x118,
    Drd = 0x102,
    ItoM = 0x188,
    ItoMCacheNear = 0x1a8,
    PciRdCur = 0x11e,
    Rfo = 0x100,
    SpecItoM = 0x18a,
    WbMtoI = 0x184,
}

pub(crate) const OPCODE_MAX: u16 = 0x7ff;

pub(crate) const fn result_mask(result: ChaTransactionResult) -> u32 {
    match result {
        ChaTransactionResult::Hit => 0x01,
        ChaTransactionResult::Miss => 0x02,
    }
}

pub(crate) const ALL_RESULTS: u32 =
    result_mask(ChaTransactionResult::Hit) | result_mask(ChaTransactionResult::Miss);

/// Intel perfmon UNC_CHA_TOR_INSERTS and UNC_CHA_TOR_OCCUPANCY select
/// all targets (bits 2-8) and both near and non-near memory (bits 22-23).
/// The extended mask starts at control bit 32.
pub(crate) const fn umask_ext(results: u32, opcode: Option<(ChaRequestSource, u16)>) -> u32 {
    let mask = 0x00c0_01fc | results;
    let Some((source, opcode)) = opcode else {
        return mask;
    };
    assert!(opcode <= OPCODE_MAX);
    // MATCH_OPC enables bits 11-21. Only IA matches before morphing.
    let premorph = (matches!(source, ChaRequestSource::Ia) as u32) << 10;
    mask | (1 << 9) | premorph | ((opcode as u32) << 11)
}

impl Request {
    pub(super) const fn umask_ext(
        self,
        source: ChaRequestSource,
        result: ChaTransactionResult,
    ) -> u32 {
        umask_ext(result_mask(result), Some((source, self as u16)))
    }
}

// Default event order, export label, source mask and hit/miss extended masks.
#[cfg(test)]
pub(super) const EXPECTED_TRANSACTIONS: [(Transaction, &str, u8, [u32; 2]); 11] = {
    use Transaction::*;
    [
        (IoPciRdCur, "io_pcirdcur", 0x04, [0xc8f3fd, 0xc8f3fe]),
        (IoItoM, "io_itom", 0x04, [0xcc43fd, 0xcc43fe]),
        (
            IoItoMCacheNear,
            "io_itomcachenear",
            0x04,
            [0xcd43fd, 0xcd43fe],
        ),
        (IoWbMtoI, "io_wbmtoi", 0x04, [0xcc23fd, 0xcc23fe]),
        (IaDrd, "ia_drd", 0x01, [0xc817fd, 0xc817fe]),
        (IaRfo, "ia_rfo", 0x01, [0xc807fd, 0xc807fe]),
        (IaItoM, "ia_itom", 0x01, [0xcc47fd, 0xcc47fe]),
        (IaSpecItoM, "ia_specitom", 0x01, [0xcc57fd, 0xcc57fe]),
        (IaClFlush, "ia_clflush", 0x01, [0xc8c7fd, 0xc8c7fe]),
        (IaWbMtoI, "ia_wbmtoi", 0x01, [0xcc27fd, 0xcc27fe]),
        (IoClFlush, "io_clflush", 0x04, [0xc8c3fd, 0xc8c3fe]),
    ]
};
