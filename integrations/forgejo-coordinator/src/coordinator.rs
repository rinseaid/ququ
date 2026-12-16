use crate::AnyError;
use ququ_coordinator::{decide, successful_tick, Decision, Job, Work};
use std::future::Future;

/// Operations needed by the train scheduler; the backing store owns persistence and job details.
pub(crate) trait Backend: Send + Sync {
    type JobHandle: Send + Sync;

    fn update<F>(&self, edit: F) -> impl Future<Output = Result<Work, AnyError>> + Send
    where
        F: FnMut(&mut Work) -> bool + Send;
    fn job(&self) -> impl Future<Output = Result<(Job, Option<Self::JobHandle>), AnyError>> + Send;
    fn job_sequence(job: &Self::JobHandle) -> Result<i64, AnyError>;
    fn start_job(&self, sequence: i64) -> impl Future<Output = Result<(), AnyError>> + Send;
    fn delete_job(
        &self,
        job: &Self::JobHandle,
    ) -> impl Future<Output = Result<(), AnyError>> + Send;
    fn job_log(
        &self,
        job: &Self::JobHandle,
    ) -> impl Future<Output = Result<String, AnyError>> + Send;
}

pub(crate) struct Coordinator<B> {
    pub(crate) backend: B,
}
impl<B: Backend> Coordinator<B> {
    pub(crate) async fn deliver(&self, id: &str) -> Result<(), AnyError> {
        self.backend.update(|work| work.deliver(id)).await?;
        Ok(())
    }
    async fn retry_job(&self, job: &B::JobHandle, now: u64) -> Result<(), AnyError> {
        self.backend
            .update(|work| {
                work.defer_retry(now);
                true
            })
            .await?;
        self.backend.delete_job(job).await
    }
    pub(crate) async fn step(&self, now: u64) -> Result<(), AnyError> {
        let work = self.backend.update(|w| w.schedule_if_due(now)).await?;
        let (job, object) = self.backend.job().await?;
        if let (Some(seq), Some(object)) = (work.running, object.as_ref()) {
            let job_seq = B::job_sequence(object)?;
            if job_seq < seq {
                // An older pass may have been created after a newer reservation.
                if matches!(job, Job::Succeeded | Job::Failed) {
                    self.backend.delete_job(object).await?;
                }
                return Ok(());
            }
            if job_seq > seq {
                return Err("job sequence exceeds reserved work; refusing to proceed".into());
            }
        }
        match decide(work.requested, work.completed, work.running, job) {
            Decision::RetryFailed => {
                eprintln!("QuQu job failed; retrying the reserved pass in 60 seconds");
                self.retry_job(object.as_ref().ok_or("job missing")?, now)
                    .await?;
            }
            Decision::Wait => (),
            Decision::Reserve => {
                self.backend.update(|w| w.reserve()).await?;
            }
            Decision::Start(seq) if now >= work.next_retry => self.backend.start_job(seq).await?,
            Decision::Start(_) => (),
            Decision::Finish(seq) => {
                let object = object.as_ref().ok_or("job missing")?;
                let log = self.backend.job_log(object).await?;
                let Some(result) = successful_tick(&log) else {
                    eprintln!(
                        "QuQu job did not report a successful final tick; retrying in 60 seconds"
                    );
                    self.retry_job(object, now).await?;
                    return Ok(());
                };
                self.backend.update(|w| w.finish(seq, &result, now)).await?;
            }
            Decision::RemoveCompletedJob => {
                let object = object.as_ref().ok_or("job missing")?;
                if B::job_sequence(object)? > work.completed {
                    return Err("unreserved job found; refusing deletion".into());
                }
                self.backend.delete_job(object).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct TestJob {
        sequence: i64,
        state: Job,
        log: String,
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
        async fn job(&self) -> Result<(Job, Option<Self::JobHandle>), AnyError> {
            let job = self.0.lock().unwrap().job.clone();
            Ok((job.as_ref().map_or(Job::Missing, |job| job.state), job))
        }
        fn job_sequence(job: &Self::JobHandle) -> Result<i64, AnyError> {
            Ok(job.sequence)
        }
        async fn start_job(&self, sequence: i64) -> Result<(), AnyError> {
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
        async fn job_log(&self, job: &Self::JobHandle) -> Result<String, AnyError> {
            Ok(job.log.clone())
        }
    }

    #[tokio::test]
    async fn scheduler_recovers_and_serializes_work_without_kubernetes() {
        let backend = MemoryBackend::default();
        let coordinator = Coordinator {
            backend: backend.clone(),
        };
        coordinator.step(100).await.unwrap(); // reserve pass one
        coordinator.step(101).await.unwrap(); // start it
        coordinator.deliver("new-event").await.unwrap();
        coordinator.step(102).await.unwrap();
        assert_eq!(backend.0.lock().unwrap().starts, 1);
        {
            let mut state = backend.0.lock().unwrap();
            let job = state.job.as_mut().unwrap();
            job.state = Job::Succeeded;
            job.log = "{\"event\":\"error\"}".into();
        }
        coordinator.step(103).await.unwrap(); // an unsuccessful tick must be retried
        drop(coordinator);
        let recovered = Coordinator {
            backend: backend.clone(),
        };
        recovered.step(162).await.unwrap();
        assert_eq!(backend.0.lock().unwrap().starts, 1);
        recovered.step(163).await.unwrap();
        assert_eq!(backend.0.lock().unwrap().starts, 2);
        {
            let mut state = backend.0.lock().unwrap();
            let job = state.job.as_mut().unwrap();
            job.state = Job::Succeeded;
            job.log = "{\"event\":\"tick\",\"result\":\"idle\"}".into();
        }
        recovered.step(164).await.unwrap(); // acknowledge pass one only
        recovered.step(165).await.unwrap(); // remove its completed job
        recovered.step(166).await.unwrap(); // reserve the event received while running
        let state = backend.0.lock().unwrap();
        assert_eq!(
            (
                state.work.requested,
                state.work.completed,
                state.work.running
            ),
            (2, 1, Some(2))
        );
        assert_eq!(state.starts, 2);
    }
}
