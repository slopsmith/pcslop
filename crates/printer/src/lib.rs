//! Laser printers for a parallel port. They answer what drivers ask and hand
//! each job to an [`Output`], which on the Mac is a [`Folder`] of PDFs.

mod folder;
mod laserjet;
mod models;
mod pjl;
mod query;
mod splitter;

pub use folder::{Folder, find_ghostscript};
pub use laserjet::LaserJet;
pub use models::{COLOR_LASERJET_4550, MODELS, Model};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Language {
    PostScript,
    Pcl,
    PclXl,
    Text,
    Other,
}

impl Language {
    pub fn extension(self) -> &'static str {
        match self {
            Language::PostScript => "ps",
            Language::Pcl => "pcl",
            Language::PclXl => "pxl",
            Language::Text => "txt",
            Language::Other => "prn",
        }
    }
}

/// What a guest printed, without the PJL around it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Job {
    /// The name the guest gave it, which can be anything.
    pub title: String,
    pub language: Language,
    pub data: Vec<u8>,
}

/// Where finished jobs go.
pub trait Output: Send {
    fn print(&mut self, job: Job);

    /// Whether it has so much to do that the printer should take no more data.
    fn busy(&self) -> bool;
}
