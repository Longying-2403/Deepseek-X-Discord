//! 后台的活。处理一个事件时要等 Discord 回话，后台的活也照样往前走。
use super::jobs::Done;
use futures_util::{StreamExt, future::LocalBoxFuture, stream::FuturesUnordered};
use rusqlite::Result;
use std::collections::VecDeque;

type Outcome<'a> = Result<Done<'a>>;

#[derive(Default)]
pub(super) struct Jobs<'a> {
    running: FuturesUnordered<LocalBoxFuture<'a, Outcome<'a>>>,
    /// 等别的请求时先跑完的，留给事件循环逐个处理。
    finished: VecDeque<Outcome<'a>>,
}

impl<'a> Jobs<'a> {
    pub fn push(&self, job: LocalBoxFuture<'a, Outcome<'a>>) {
        self.running.push(job);
    }

    pub fn is_empty(&self) -> bool {
        self.running.is_empty() && self.finished.is_empty()
    }

    pub async fn next(&mut self) -> Option<Outcome<'a>> {
        match self.finished.pop_front() {
            Some(done) => Some(done),
            None => self.running.next().await,
        }
    }

    /// 等一个请求。后台的活可能正占着同一条路由的队列，不让它们走完，这边就永远轮不到。
    pub async fn wait<T>(&mut self, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                result = &mut work => return result,
                Some(done) = self.running.next(), if !self.running.is_empty() => {
                    self.finished.push_back(done);
                }
            }
        }
    }
}
