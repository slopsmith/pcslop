//! What the JIT remembers about a translated block, packed since a guest can have millions.

use crate::cache::Site;
use crate::code::Source;
use crate::translate::X87Snap;

pub struct BlockInfo {
    pub va: u64,
    pub site: Site,
    /// The address it was translated for, which for a block that `moves` is not
    /// the only one. `boundaries` and `chains` have addresses on the same page.
    pub eip: u32,
    pub insns: u32,
    pub interp_after: Option<u16>,
    /// The x87 control word and full slots when it was first translated,
    /// what a later tier-2 compile assumes at its entry.
    pub x87_entry: Option<(u16, u8)>,
    /// Executions checked against the interpreter in verify mode.
    pub verified: u8,
    /// Whether tier 2 compiled it.
    pub tier2: bool,
    pub lists: Lists,
    /// Every guest byte the translation read, by page offset; None when it
    /// read the next page too, so the block cannot move to a copy of its page.
    pub source: Option<Source>,
    pub rare: Option<Box<Rare>>,
}

/// What few blocks have.
pub struct Rare {
    pub x87: Box<[(u32, X87Snap)]>,
    /// The block's first execution counter (entries) and its exits' targets,
    /// whose counters follow.
    pub counters: Option<(usize, Vec<u32>)>,
}

impl BlockInfo {
    /// The instructions as (code word, EIP).
    pub fn boundaries(&self) -> impl DoubleEndedIterator<Item = (u32, u32)> {
        self.lists.near(0, self.eip)
    }

    /// Chain sites as (code word, target EIP), all on the block's page.
    pub fn chains(&self) -> impl DoubleEndedIterator<Item = (u32, u32)> {
        self.lists.near(1, self.eip)
    }

    /// See `Compiled::stubs`.
    pub fn stubs(&self) -> impl DoubleEndedIterator<Item = (u32, u32)> {
        self.lists.near(2, 0)
    }

    /// Where calls push predicted returns, as (code word, the branch there).
    pub fn returns(&self) -> impl Iterator<Item = (u32, u32)> {
        self.lists.words[self.lists.ends[2] as usize..].as_chunks().0.iter().map(|&[word, branch]| (word, branch))
    }

    pub fn x87(&self) -> &[(u32, X87Snap)] {
        self.rare.as_ref().map_or(&[], |r| &r.x87)
    }

    pub fn counters(&self) -> Option<&(usize, Vec<u32>)> {
        self.rare.as_ref()?.counters.as_ref()
    }
}

/// Four lists of pairs in one allocation. The first three have pairs of a code
/// word and the low half of an address near the block's, or of another code word.
pub struct Lists {
    words: Box<[u32]>,
    ends: [u16; 3],
}

impl Lists {
    pub fn new(eip: u32, boundaries: &[(u32, u32)], chains: &[(u32, u32)], stubs: &[(u32, u32)], returns: &[(u32, u32)]) -> Lists {
        let mut words = Vec::with_capacity(boundaries.len() + chains.len() + stubs.len() + 2 * returns.len());
        let ends = [(boundaries, eip), (chains, eip), (stubs, 0x8000)].map(|(list, near)| {
            for &(word, other) in list {
                let far = other.wrapping_sub(near).wrapping_add(0x8000);
                assert!(word <= 0xffff && far <= 0xffff, "a block reaches further than its bookkeeping can say");
                words.push(word << 16 | other & 0xffff);
            }
            u16::try_from(words.len()).expect("a block has too many instructions for its bookkeeping")
        });
        words.extend(returns.iter().flat_map(|&(word, branch)| [word, branch]));
        Lists { words: words.into(), ends }
    }

    fn near(&self, list: usize, eip: u32) -> impl DoubleEndedIterator<Item = (u32, u32)> {
        let start = if list == 0 { 0 } else { self.ends[list - 1] };
        let code_words = list == 2;
        self.words[start as usize..self.ends[list] as usize].iter().map(move |&w| {
            let low = w & 0xffff;
            let near = eip.wrapping_add((low as u16).wrapping_sub(eip as u16) as i16 as u32);
            (w >> 16, if code_words { low } else { near })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_lists_give_back_what_went_in() {
        for eip in [0x1000u32, 0x7fff_8000, 0xffff_fff0, 0] {
            let near = [(0, eip), (7, eip.wrapping_add(0xfff)), (0xffff, eip.wrapping_sub(0xfff))];
            let b = BlockInfo {
                va: 0,
                site: crate::cache::CodeCache::new(1 << 20).site(crate::layout::CODE_CACHE),
                eip,
                insns: 0,
                interp_after: None,
                x87_entry: None,
                verified: 0,
                tier2: false,
                lists: Lists::new(eip, &near, &near[1..], &[(3, 0xffff), (4, 1)], &[(9, 0x1400_0000)]),
                source: None,
                rare: None,
            };
            assert_eq!(b.boundaries().collect::<Vec<_>>(), near);
            assert_eq!(b.chains().collect::<Vec<_>>(), near[1..]);
            assert_eq!(b.stubs().collect::<Vec<_>>(), [(3, 0xffff), (4, 1)]);
            assert_eq!(b.returns().collect::<Vec<_>>(), [(9, 0x1400_0000)]);
        }
    }
}
