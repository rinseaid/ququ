use crate::AnyError;
use ququ_coordinator::{Decision, Job, PassOutcome, Sequence, Timestamp, Work};
use std::future::Future;

pub(crate) trait JobHandle: Send + Sync {
    fn status(&self) -> Job;
    fn sequence(&self) -> Result<Sequence, AnyError>;
}

/// Operations needed by the train scheduler; the backing store owns persistence and job details.
pub(crate) trait Backend: Send + Sync {
    type JobHandle: JobHandle;

    fn update<F>(&self, edit: F) -> impl Future<Output = Result<Work, AnyError>> + Send
    where
        F: FnMut(&mut Work) -> bool + Send;
    fn job(&self) -> impl Future<Output = Result<Option<Self::JobHandle>, AnyError>> + Send;
    fn start_job(&self, sequence: Sequence) -> impl Future<Output = Result<(), AnyError>> + Send;
    fn delete_job(
        &self,
        job: &Self::JobHandle,
    ) -> impl Future<Output = Result<(), AnyError>> + Send;
    fn job_log(
        &self,
        job: &Self::JobHandle,
    ) -> impl Future<Output = Result<Option<String>, AnyError>> + Send;
}

pub(crate) struct Coordinator<B> {
    pub(crate) backend: B,
}
impl<B: Backend> Coordinator<B> {
    pub(crate) async fn deliver(&self, id: &str) -> Result<(), AnyError> {
        self.backend.update(|work| work.deliver(id)).await?;
        Ok(())
    }
    pub(crate) async fn step(&self, now: Timestamp) -> Result<(), AnyError> {
        let work = self.backend.update(|w| w.schedule_if_due(now)).await?;
        let job = self.backend.job().await?;
        if let (Some(sequence), Some(job)) = (work.running, job.as_ref()) {
            if !self.matches_reservation(sequence, job).await? {
                return Ok(());
            }
        }
        let status = job.as_ref().map_or(Job::Missing, JobHandle::status);
        self.apply_decision(work.decision(status, now), job.as_ref(), now)
            .await
    }

    async fn apply_decision(
        &self,
        decision: Decision,
        job: Option<&B::JobHandle>,
        now: Timestamp,
    ) -> Result<(), AnyError> {
        let handle = || job.ok_or("job missing");
        match decision {
            Decision::Wait => (),
            Decision::Reserve => {
                self.backend.update(|w| w.reserve()).await?;
            }
            Decision::Start(seq) => self.backend.start_job(seq).await?,
            Decision::Finish(seq) => self.finish_job(handle()?, seq, now).await?,
            Decision::RemoveCompletedJob(completed) => {
                self.remove_completed(handle()?, completed).await?;
            }
        }
        Ok(())
    }

    async fn finish_job(
        &self,
        job: &B::JobHandle,
        seq: Sequence,
        now: Timestamp,
    ) -> Result<(), AnyError> {
        let outcome = if job.status() == Job::Failed {
            PassOutcome::Failed
        } else {
            PassOutcome::from_log(self.backend.job_log(job).await?.as_deref())
        };
        let updated = self
            .backend
            .update(|work| work.record(seq, outcome, now))
            .await?;
        if updated.retry_scheduled(seq) {
            eprintln!("QuQu pass {seq} reported {outcome:?}, retrying in 60 seconds");
            self.backend.delete_job(job).await?;
        }
        Ok(())
    }

    async fn remove_completed(
        &self,
        object: &B::JobHandle,
        completed: Sequence,
    ) -> Result<(), AnyError> {
        if object.sequence()? > completed {
            return Err("unreserved job found; refusing deletion".into());
        }
        self.backend.delete_job(object).await
    }

    async fn matches_reservation(
        &self,
        reserved: Sequence,
        object: &B::JobHandle,
    ) -> Result<bool, AnyError> {
        match object.sequence()?.cmp(&reserved) {
            std::cmp::Ordering::Equal => Ok(true),
            std::cmp::Ordering::Less => {
                // An older pass may have been created after a newer reservation.
                if matches!(object.status(), Job::Succeeded | Job::Failed) {
                    self.backend.delete_job(object).await?;
                }
                Ok(false)
            }
            std::cmp::Ordering::Greater => {
                Err("job sequence exceeds reserved work; refusing to proceed".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct TestJob {
        sequence: Sequence,
        state: Job,
        log: String,
    }
    impl JobHandle for TestJob {
        fn status(&self) -> Job {
            self.state
        }
        fn sequence(&self) -> Result<Sequence, AnyError> {
            Ok(self.sequence)
        }
    }

    #[derive(Default)]
    struct MemoryState {
        work: Work,
        job: Option<TestJob>,
        starts: usize,
    }
    #[derive(Clone, Default)]
    struct MemoryBackend(Arc<Mutex<MemoryState>>);
    impl Backend for MemoryBackend {
        type JobHandle = TestJob;
        async fn update<F>(&self, mut edit: F) -> Result<Work, AnyError>
        where
            F: FnMut(&mut Work) -> bool + Send,
        {
            let mut state = self.0.lock().unwrap();
            edit(&mut state.work);
            Ok(state.work.clone())
        }
        async fn job(&self) -> Result<Option<Self::JobHandle>, AnyError> {
            Ok(self.0.lock().unwrap().job.clone())
        }
        async fn start_job(&self, sequence: Sequence) -> Result<(), AnyError> {
            let mut state = self.0.lock().unwrap();
            assert!(state.job.is_none(), "scheduler started overlapping jobs");
            state.job = Some(TestJob {
                sequence,
                state: Job::Running,
                log: String::new(),
            });
            state.starts += 1;
            Ok(())
        }
        async fn delete_job(&self, _: &Self::JobHandle) -> Result<(), AnyError> {
            self.0.lock().unwrap().job = None;
            Ok(())
        }
        async fn job_log(&self, job: &Self::JobHandle) -> Result<Option<String>, AnyError> {
            Ok(Some(job.log.clone()))
        }
    }

    #[tokio::test]
    async fn unreserved_job_is_neither_acknowledged_nor_deleted() {
        let backend = MemoryBackend::default();
        backend.0.lock().unwrap().job = Some(TestJob {
            sequence: Sequence(2),
            state: Job::Succeeded,
            log: r#"{"event":"tick","result":"idle"}"#.into(),
        });
        let scheduler = Coordinator {
            backend: backend.clone(),
        };
        assert!(scheduler.step(Timestamp(100)).await.is_err());
        let state = backend.0.lock().unwrap();
        assert_eq!(state.work.completed, Sequence(0));
        assert_eq!(state.job.as_ref().unwrap().sequence, Sequence(2));
    }

    #[tokio::test]
    async fn scheduler_recovers_and_serializes_work_without_kubernetes() {
        let backend = MemoryBackend::default();
        let coordinator = Coordinator {
            backend: backend.clone(),
        };
        coordinator.step(Timestamp(100)).await.unwrap(); // reserve pass one
        coordinator.step(Timestamp(101)).await.unwrap(); // start it
        coordinator.deliver("new-event").await.unwrap();
        coordinator.step(Timestamp(102)).await.unwrap();
        assert_eq!(backend.0.lock().unwrap().starts, 1);
        {
            let mut state = backend.0.lock().unwrap();
            let job = state.job.as_mut().unwrap();
            job.state = Job::Succeeded;
            job.log = "{\"event\":\"error\"}".into();
        }
        coordinator.step(Timestamp(103)).await.unwrap(); // an unsuccessful tick must be retried
        drop(coordinator);
        let recovered = Coordinator {
            backend: backend.clone(),
        };
        recovered.step(Timestamp(162)).await.unwrap();
        assert_eq!(backend.0.lock().unwrap().starts, 1);
        recovered.step(Timestamp(163)).await.unwrap();
        assert_eq!(backend.0.lock().unwrap().starts, 2);
        {
            let mut state = backend.0.lock().unwrap();
            let job = state.job.as_mut().unwrap();
            job.state = Job::Succeeded;
            job.log = "{\"event\":\"tick\",\"result\":\"idle\"}".into();
        }
        recovered.step(Timestamp(164)).await.unwrap(); // acknowledge pass one only
        recovered.step(Timestamp(165)).await.unwrap(); // remove its completed job
        recovered.step(Timestamp(166)).await.unwrap(); // reserve the event received while running
        let state = backend.0.lock().unwrap();
        assert_eq!(
            (
                state.work.requested,
                state.work.completed,
                state.work.running
            ),
            (Sequence(2), Sequence(1), Some(Sequence(2)))
        );
        assert_eq!(state.starts, 2);
    }
}
