//! Separate store for the Bitcoin payment history.

#![warn(clippy::cast_lossless)]

use zksync_db_connection::connection::DbMarker;
pub use zksync_db_connection::{
    connection::Connection, connection_pool::ConnectionPool, error::DalResult,
};

use crate::{via_indexer_dal::ViaIndexerDal, via_transactions_dal::ViaTransactionsDal};

pub mod models;
pub mod via_indexer_dal;
pub mod via_transactions_dal;

// This module is private and serves as a way to seal the trait.
mod private {
    pub trait Sealed {}
}

// Here we are making the trait sealed, because it should be public to function correctly, but we don't
// want to allow any other downstream implementations of this trait.
pub trait IndexerDal<'a>: private::Sealed
where
    Self: 'a,
{
    fn via_transactions_dal(&mut self) -> ViaTransactionsDal<'_, 'a>;
    fn via_indexer_dal(&mut self) -> ViaIndexerDal<'_, 'a>;
}

#[derive(Clone, Debug)]
pub struct Indexer;

impl DbMarker for Indexer {}
// Implement the sealed trait for the struct itself.
impl private::Sealed for Connection<'_, Indexer> {}

impl<'a> IndexerDal<'a> for Connection<'a, Indexer> {
    fn via_transactions_dal(&mut self) -> ViaTransactionsDal<'_, 'a> {
        ViaTransactionsDal { storage: self }
    }

    fn via_indexer_dal(&mut self) -> ViaIndexerDal<'_, 'a> {
        ViaIndexerDal { storage: self }
    }
}
