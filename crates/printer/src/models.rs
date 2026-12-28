/// What makes one printer differ from another to a driver.
pub struct Model {
    /// In machine files.
    pub id: &'static str,
    pub name: &'static str,
    /// The IEEE 1284 device ID.
    pub device_id: &'static str,
    /// The answer to `@PJL INFO ID`.
    pub pjl_id: &'static str,
    /// `product`, `version` and `revision` in PostScript.
    pub product: &'static str,
    pub version: &'static str,
    pub revision: u32,
    pub memory: u32,
}

pub const MODELS: [&Model; 1] = [&COLOR_LASERJET_4550];

/// The device ID is that of Red Hat bug 139799, without MLC. Windows also takes the
/// last two fields for MFG and MDL, which leads XP to its PostScript driver.
pub const COLOR_LASERJET_4550: Model = Model {
    id: "hp-color-laserjet-4550",
    name: "HP Color LaserJet 4550",
    device_id: "MFG:Hewlett-Packard;CMD:PJL,PCL,PCLXL,POSTSCRIPT;MDL:HP Color LaserJet 4550;CLS:PRINTER;\
                DES:Hewlett-Packard Color LaserJet 4550;MFG_PS:HP;MDL_PS:Color_LaserJet_4550_PS;",
    pjl_id: "HP Color LaserJet 4550 ",
    product: "HP Color LaserJet 4550 ",
    version: "3010.107",
    revision: 0,
    memory: 128 << 20,
};
