//! The actor's batches and jobs: starting a batch, queueing its jobs,
//! launching what the scheduler admits, and settling each as it finishes.

use super::{Actor, Internal};
use crate::handle::{BatchStatus, Event};
use crate::plan::Plan;
use crate::runner::{run_job, JobOutcome};
use crate::sched::Ticket;
use git_scylla_core::{
    Batch, BatchId, BatchSummary, Job, JobId, JobOrigin, JobState, LogLine, RepoId,
};
use std::time::SystemTime;
use tokio_util::sync::CancellationToken;

pub(super) struct BatchRun {
    pub(super) batch: Batch,
    pub(super) cancel: CancellationToken,
    pub(super) outstanding: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Settled {
    Ran,
    NotStarted,
    NeverLaunched,
}

impl Actor {
    pub(super) fn start_batch(&mut self, plan: Plan, origin: JobOrigin) -> BatchId {
        let id = BatchId(self.next_batch);
        self.next_batch += 1;
        let cancel = self.stopping.child_token();
        let mut job_ids = Vec::new();

        // A plan with no template is an undo with nothing to undo. Its skips
        // have no action to be recorded against, and the sheet showed them.
        if let Some(template) = &plan.action {
            for (repo, why) in &plan.skipped {
                let job_id = self.alloc_job();
                let job = Job::skipped(
                    job_id,
                    Some(id),
                    origin,
                    repo.clone(),
                    template.clone(),
                    why.clone(),
                );
                self.announce(&job);
                self.jobs.insert(job_id, job);
                job_ids.push(job_id);
            }
        }

        let mut outstanding = 0;
        for (repo, action) in &plan.eligible {
            let job_id = self.alloc_job();
            let mut job = Job::queued(job_id, Some(id), origin, repo.clone(), action.clone());
            job.branch_before =
                self.snapshots.get(repo).and_then(|s| s.branch()).map(str::to_string);
            self.enqueue(job, action.is_network());
            job_ids.push(job_id);
            outstanding += 1;
        }

        self.batches.insert(
            id,
            BatchRun {
                batch: Batch {
                    id,
                    action: plan.action.clone(),
                    origin,
                    jobs: job_ids,
                    started_at: SystemTime::now(),
                    finished_at: None,
                    undoes: None,
                },
                cancel,
                outstanding,
            },
        );
        if outstanding == 0 {
            self.finish_batch(id);
        }
        id
    }

    /// Start `plan` as the undo of `batch`.
    pub(super) fn start_undo(&mut self, batch: BatchId, plan: Plan) -> BatchId {
        let id = self.start_batch(plan, JobOrigin::User);
        if let Some(run) = self.batches.get_mut(&id) {
            run.batch.undoes = Some(batch);
        }
        id
    }

    pub(super) fn cancel_batch(&mut self, id: BatchId) {
        let Some(run) = self.batches.get(&id) else { return };
        run.cancel.cancel();
        let queued =
            self.sched.drain_queued(|t| self.jobs.get(&t.job).and_then(|j| j.batch) == Some(id));
        for ticket in queued {
            self.set_job_state(ticket.job, JobState::Cancelled);
            self.job_settled(ticket.job, &ticket.repo, Settled::NeverLaunched);
        }
    }

    pub(super) fn alloc_job(&mut self) -> JobId {
        let id = JobId(self.next_job);
        self.next_job += 1;
        id
    }

    pub(super) fn announce(&self, job: &Job) {
        self.emit(Event::JobStateChanged {
            id: job.id,
            batch: job.batch,
            origin: job.origin,
            repo: job.repo.clone(),
            state: job.state.clone(),
        });
    }

    pub(super) fn enqueue(&mut self, job: Job, network: bool) {
        self.announce(&job);
        let ticket = Ticket {
            job: job.id,
            repo: job.repo.clone(),
            family: self.family_of(&job.repo).clone(),
            host: self.host_of(&job.repo),
            class: job.origin,
            network,
        };
        self.jobs.insert(job.id, job);
        self.sched.enqueue(ticket);
    }

    pub(super) fn host_of(&self, repo: &RepoId) -> Option<String> {
        let snap = self.snapshots.get(repo)?;
        let preferred = snap.upstream.as_ref().map(|u| u.remote.as_str()).unwrap_or("origin");
        snap.remotes
            .iter()
            .find(|r| r.name == preferred)
            .or_else(|| snap.remotes.first())
            .and_then(|r| r.host.clone())
    }

    /// Launch every job the scheduler admits, each on a task of its own.
    pub(super) fn launch_jobs(&mut self) {
        for launch in self.sched.launchable() {
            let Some(job) = self.jobs.get(&launch.job) else {
                self.sched.finished(&launch.repo);
                continue;
            };
            let (id, repo, action) = (job.id, job.repo.clone(), job.action.clone());
            let Some(found) = self.found.get(&repo).cloned() else {
                self.set_job_state(id, JobState::Failed { code: -1 });
                self.job_settled(id, &repo, Settled::NotStarted);
                continue;
            };
            let cancel = job
                .batch
                .and_then(|b| self.batches.get(&b))
                .map(|b| b.cancel.clone())
                .unwrap_or_else(|| self.stopping.child_token());

            self.held.insert(id, launch.permits);
            self.set_job_state(id, JobState::Running);
            if let Some(j) = self.jobs.get_mut(&id) {
                j.started_at = Some(SystemTime::now());
            }

            let internal = self.internal.clone();
            let env = self.config.extra_env.clone();
            let timeout = self.config.limits.deadline_for(&action);
            tokio::spawn(async move {
                let outcome = run_job(&found.path, &action, timeout, &cancel, &env).await;
                let _ =
                    internal.send(Internal::JobFinished { id, outcome: Box::new(outcome) }).await;
            });
        }
    }

    /// Record how a job that ran turned out, and settle it.
    pub(super) fn job_finished(&mut self, id: JobId, outcome: JobOutcome) {
        let Some(job) = self.jobs.get_mut(&id) else { return };
        let repo = job.repo.clone();
        job.steps = outcome.steps;
        job.head_before = outcome.head_before;
        job.head_after = outcome.head_after;
        job.finished_at = Some(SystemTime::now());
        let lines = outcome.log;
        if !lines.is_empty() {
            job.log.extend(lines.iter().cloned());
            self.emit(Event::JobLogAppended { id, lines });
        }
        self.set_job_state(id, outcome.state);
        if let Some(job) = self.jobs.get(&id).cloned() {
            self.record_fetch(&job);
            if job.origin == JobOrigin::Background {
                self.evict_background(id);
            }
        }
        self.job_settled(id, &repo, Settled::Ran);
    }

    pub(super) fn job_settled(&mut self, id: JobId, repo: &RepoId, settled: Settled) {
        self.held.remove(&id);
        match settled {
            Settled::Ran => {
                self.sched.finished(repo);
                // A job can change what the whole family shares: a fetch moves
                // the remote refs, a branch or stash the local ones. A member
                // with a job of its own in flight is probed once that finishes.
                let family = self.family_of(repo).clone();
                let members: Vec<RepoId> = self
                    .found
                    .iter()
                    .filter(|(id, f)| *id == repo || f.kind.family(id) == &family)
                    .map(|(id, _)| id.clone())
                    .collect();
                for member in members {
                    self.request_probe(&member);
                }
            }
            Settled::NotStarted => self.sched.finished(repo),
            Settled::NeverLaunched => {}
        }
        if let Some(batch_id) = self.jobs.get(&id).and_then(|j| j.batch) {
            if let Some(run) = self.batches.get_mut(&batch_id) {
                run.outstanding = run.outstanding.saturating_sub(1);
                if run.outstanding == 0 {
                    self.finish_batch(batch_id);
                }
            }
        }
    }

    pub(super) fn finish_batch(&mut self, id: BatchId) {
        let Some(run) = self.batches.get_mut(&id) else { return };
        run.batch.finished_at = Some(SystemTime::now());
        let Some(run) = self.batches.get(&id) else { return };
        let summary = self.summary(run);
        self.emit(Event::BatchDone { id, summary });
    }

    /// How a batch turned out so far. The one place a summary is worked out,
    /// so a batch asked about agrees with the `BatchDone` it announced.
    pub(super) fn summary(&self, run: &BatchRun) -> BatchSummary {
        let duration = run.batch.duration().unwrap_or_default();
        let jobs = run.batch.jobs.iter().filter_map(|j| self.jobs.get(j));
        BatchSummary::of(jobs, duration)
    }

    pub(super) fn set_job_state(&mut self, id: JobId, state: JobState) {
        if let Some(job) = self.jobs.get_mut(&id) {
            job.state = state.clone();
            if state.is_terminal() && job.finished_at.is_none() {
                job.finished_at = Some(SystemTime::now());
            }
            let (repo, batch, origin) = (job.repo.clone(), job.batch, job.origin);
            self.emit(Event::JobStateChanged { id, batch, origin, repo, state });
        }
    }

    pub(super) fn evict_background(&mut self, id: JobId) {
        self.background_done.push_back(id);
        while self.background_done.len() > self.config.background_history {
            if let Some(old) = self.background_done.pop_front() {
                self.jobs.remove(&old);
            }
        }
    }

    pub(super) fn job_log(&self, id: JobId) -> Vec<LogLine> {
        self.jobs.get(&id).map(|j| j.log.clone()).unwrap_or_default()
    }

    /// The jobs of `batch`, in the order they were made.
    pub(super) fn jobs_of(&self, batch: BatchId) -> Vec<Job> {
        let mut jobs: Vec<Job> = self
            .batches
            .get(&batch)
            .map(|b| b.batch.jobs.iter().filter_map(|id| self.jobs.get(id).cloned()).collect())
            .unwrap_or_default();
        jobs.sort_by_key(|j| j.id);
        jobs
    }

    /// The background jobs still kept, in the order they finished.
    pub(super) fn background_jobs(&self) -> Vec<Job> {
        self.background_done.iter().filter_map(|id| self.jobs.get(id).cloned()).collect()
    }

    pub(super) fn batch_status(&self, id: BatchId) -> BatchStatus {
        match self.batches.get(&id) {
            None => BatchStatus::Unknown,
            Some(run) if run.outstanding > 0 => BatchStatus::Running,
            Some(run) => BatchStatus::Finished(self.summary(run)),
        }
    }
}
