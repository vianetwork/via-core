use std::{collections::HashMap, sync::Arc};

use anyhow::Context;
use bitcoin::Transaction;

use super::withdrawal::WithdrawalSession;
use crate::{
    traits::ISession,
    types::{SessionOperation, SessionType},
};

pub struct SessionManager {
    pub sessions: HashMap<SessionType, Arc<dyn ISession>>,
}

impl SessionManager {
    pub fn new(sessions: HashMap<SessionType, Arc<dyn ISession>>) -> Self {
        Self { sessions }
    }

    fn session(&self, kind: SessionType) -> anyhow::Result<&dyn ISession> {
        self.sessions.get(&kind).map(Arc::as_ref).context("Session not found")
    }

    pub(crate) fn withdrawal(&self) -> anyhow::Result<&WithdrawalSession> {
        self.session(SessionType::Withdrawal)?
            .as_any()
            .downcast_ref()
            .context("Missing withdrawal authorizer")
    }

    pub async fn prepare_session(&self) -> anyhow::Result<()> {
        for session in self.sessions.values() {
            session.prepare_session().await?;
        }
        Ok(())
    }

    pub async fn get_next_session(&self) -> anyhow::Result<Option<SessionOperation>> {
        for session in self.sessions.values() {
            if let Some(op) = session.session().await? {
                return Ok(Some(op));
            }
        }
        Ok(None)
    }

    pub async fn is_session_in_progress(
        &self,
        session_op: &SessionOperation,
    ) -> anyhow::Result<bool> {
        self.session(session_op.get_session_type())?.is_session_in_progress(session_op).await
    }

    pub async fn verify_message(&self, session_op: &SessionOperation) -> anyhow::Result<bool> {
        self.session(session_op.get_session_type())?.verify_message(session_op).await
    }

    pub async fn before_process_session(
        &self,
        session_op: &SessionOperation,
    ) -> anyhow::Result<bool> {
        self.session(session_op.get_session_type())?.before_process_session(session_op).await
    }

    pub async fn before_broadcast_final_transaction(
        &self,
        session_op: &SessionOperation,
    ) -> anyhow::Result<bool> {
        self.session(session_op.get_session_type())?
            .before_broadcast_final_transaction(session_op)
            .await
    }

    pub async fn after_broadcast_final_transaction(
        &self,
        transaction: &Transaction,
        session_op: &SessionOperation,
    ) -> anyhow::Result<bool> {
        self.session(session_op.get_session_type())?
            .after_broadcast_final_transaction(transaction, session_op)
            .await
    }

    pub async fn is_bridge_session_already_processed(
        &self,
        session_op: &SessionOperation,
    ) -> anyhow::Result<bool> {
        self.session(session_op.get_session_type())?
            .is_bridge_session_already_processed(session_op)
            .await
    }
}
