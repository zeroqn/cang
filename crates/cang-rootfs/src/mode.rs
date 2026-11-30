//! The two shapes a guest's `/` can take, and the one flag that chooses the
//! older one.

/// How a launch composes the guest's `/`.
///
/// There are exactly two shapes and no third state to name: either one
/// host-composed virtio-fs export is `/`, or a read-only block image is the
/// overlay's lower half.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RootMode {
    /// One host-composed virtio-fs export is `/` (`--no-block-root`).
    VirtioFs,
    /// A read-only btrfs farm image on virtio-blk, composed by the guest's own
    /// init as an overlayfs lower over a tmpfs upper ([`crate::plan::upper_mib`]).
    ///
    /// This is the default: a guest whose `/` is a block image keeps its
    /// writable layer and its reads off the virtio-fs share.
    #[default]
    Block,
}

impl RootMode {
    /// The mode a launch gets unless it opts out.
    pub const DEFAULT: Self = Self::Block;

    /// The value cang logs and profiles a launch's root shape with.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::VirtioFs => "virtiofs",
            Self::Block => "blk",
        }
    }

    /// Whether this mode composes the root from a block image at all.
    ///
    /// The one question the rest of the crate asks a mode: a virtio-fs launch
    /// builds no image and caches no state file.
    pub fn is_block(self) -> bool {
        matches!(self, Self::Block)
    }
}

/// The way out of a refusal, and the only opt-out this composition has.
///
/// The same spelling is the CLI flag (`cang --no-block-root`) and the
/// `[root] block = false` config key's command-line twin, so a refusal that
/// names it names the exact thing a user can type.
pub const OPT_OUT_FLAG: &str = "--no-block-root";

#[cfg(test)]
mod tests {
    use super::*;

    /// Block composition is the default: a launch that says nothing about its
    /// root gets the image, and the older shape is the thing that has to be
    /// asked for.
    #[test]
    fn the_block_root_is_the_default_mode() {
        assert_eq!(RootMode::default(), RootMode::Block);
        assert_eq!(RootMode::DEFAULT, RootMode::Block);
        assert!(RootMode::default().is_block());
        assert!(!RootMode::VirtioFs.is_block());
    }

    /// The two names are the ones cang's logs and profile rows carry, so a
    /// report that reads `blk` and the code that writes it agree.
    #[test]
    fn a_mode_names_itself_for_logging() {
        assert_eq!(RootMode::VirtioFs.as_str(), "virtiofs");
        assert_eq!(RootMode::Block.as_str(), "blk");
    }

    /// The refusal's way out is a spelling a user can type, and it is the flag
    /// the CLI parses.
    #[test]
    fn the_opt_out_flag_is_the_cli_flag() {
        assert_eq!(OPT_OUT_FLAG, "--no-block-root");
    }
}
