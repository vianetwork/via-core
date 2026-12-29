//! Separate store for the Bitcoin payment history.

#![warn(clippy::cast_lossless)]

use zksync_db_connection::connection::DbMarker;
pub use zksync_db_connection::{connection::Connection, connection_pool::ConnectionPool};

use crate::via_indexer_dal::ViaIndexerDal;

pub mod models;
pub mod via_indexer_dal;

mod private {
    pub trait Sealed {}
}

pub trait IndexerDal<'a>: private::Sealed
where
    Self: 'a,
{
    fn via_indexer_dal(&mut self) -> ViaIndexerDal<'_, 'a>;
}

#[derive(Clone, Debug)]
pub struct Indexer;

impl DbMarker for Indexer {}
impl private::Sealed for Connection<'_, Indexer> {}

impl<'a> IndexerDal<'a> for Connection<'a, Indexer> {
    fn via_indexer_dal(&mut self) -> ViaIndexerDal<'_, 'a> {
        ViaIndexerDal { storage: self }
    }
}
