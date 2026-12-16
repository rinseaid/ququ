use crate::AnyError;
use axum::http::StatusCode;
use ququ_coordinator::{Job, Work};
use serde_json::{json, Value};

pub(crate) struct Kubernetes {
    pub(crate) http: reqwest::Client,
    pub(crate) base: String,
    pub(crate) namespace: String,
    pub(crate) job_name: String,
    pub(crate) work_name: String,
    pub(crate) token_file: String,
    pub(crate) job_template: Value,
}

impl Kubernetes {
    fn token(&self) -> Result<String, AnyError> {
        Ok(std::fs::read_to_string(&self.token_file)?)
    }
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<reqwest::Response, AnyError> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(self.token()?);
        if let Some(body) = body {
            request = request.json(&body);
        }
        Ok(request.send().await?)
    }
    async fn get(&self, path: &str) -> Result<Option<Value>, AnyError> {
        let response = self.request(reqwest::Method::GET, path, None).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(response.error_for_status()?.json().await?))
    }
    fn work_path(&self) -> String {
        format!(
            "/api/v1/namespaces/{}/configmaps/{}",
            self.namespace, self.work_name
        )
    }
    pub(crate) async fn work(&self) -> Result<(Value, Work), AnyError> {
        let cm = self
            .get(&self.work_path())
            .await?
            .ok_or("work ConfigMap missing")?;
        let raw = cm
            .pointer("/data/work.json")
            .and_then(Value::as_str)
            .ok_or("work state missing")?;
        let work: Work = serde_json::from_str(raw)?;
        work.validate().map_err(|e| -> AnyError { e.into() })?;
        Ok((cm, work))
    }
    // Versioned replace gives event delivery and the coordinator the same atomic update boundary.
    pub(crate) async fn update<F>(&self, mut edit: F) -> Result<Work, AnyError>
    where
        F: FnMut(&mut Work) -> bool,
    {
        for _ in 0..12 {
            let (mut cm, mut work) = self.work().await?;
            if !edit(&mut work) {
                return Ok(work);
            }
            work.validate().map_err(|e| -> AnyError { e.into() })?;
            cm.pointer("/metadata/resourceVersion")
                .and_then(Value::as_str)
                .ok_or("resource version missing")?;
            cm["data"]["work.json"] = json!(serde_json::to_string(&work)?);
            if let Some(metadata) = cm.get_mut("metadata").and_then(Value::as_object_mut) {
                metadata.remove("managedFields");
            }
            let response = self
                .request(reqwest::Method::PUT, &self.work_path(), Some(cm))
                .await?;
            if response.status() == StatusCode::CONFLICT {
                continue;
            }
            response.error_for_status()?;
            return Ok(work);
        }
        Err("too many work ConfigMap conflicts".into())
    }
    fn job_path(&self) -> String {
        format!(
            "/apis/batch/v1/namespaces/{}/jobs/{}",
            self.namespace, self.job_name
        )
    }
    pub(crate) async fn job(&self) -> Result<(Job, Option<Value>), AnyError> {
        let Some(value) = self.get(&self.job_path()).await? else {
            return Ok((Job::Missing, None));
        };
        let status = if !value
            .pointer("/metadata/deletionTimestamp")
            .unwrap_or(&Value::Null)
            .is_null()
        {
            Job::Deleting
        } else if value
            .pointer("/status/conditions")
            .and_then(Value::as_array)
            .is_some_and(|c| {
                c.iter()
                    .any(|x| x["type"] == "Complete" && x["status"] == "True")
            })
        {
            Job::Succeeded
        } else if value
            .pointer("/status/conditions")
            .and_then(Value::as_array)
            .is_some_and(|c| {
                c.iter()
                    .any(|x| x["type"] == "Failed" && x["status"] == "True")
            })
        {
            Job::Failed
        } else {
            Job::Running
        };
        Ok((status, Some(value)))
    }
    pub(crate) fn job_sequence(job: &Value) -> Result<i64, AnyError> {
        Ok(job
            .pointer("/metadata/annotations/ququ-sequence")
            .and_then(Value::as_str)
            .ok_or("job sequence missing")?
            .parse()?)
    }
    pub(crate) async fn delete_job(&self, job: &Value) -> Result<(), AnyError> {
        let uid = job
            .pointer("/metadata/uid")
            .and_then(Value::as_str)
            .ok_or("job uid missing")?;
        self.request(reqwest::Method::DELETE, &self.job_path(), Some(json!({"apiVersion":"v1","kind":"DeleteOptions","propagationPolicy":"Foreground","preconditions":{"uid":uid}}))).await?.error_for_status()?;
        Ok(())
    }
    pub(crate) async fn job_log(&self, job: &Value) -> Result<String, AnyError> {
        let uid = job
            .pointer("/metadata/uid")
            .and_then(Value::as_str)
            .ok_or("job uid missing")?;
        let path = format!(
            "/api/v1/namespaces/{}/pods?labelSelector=job-name%3D{}",
            self.namespace, self.job_name
        );
        let pods = self.get(&path).await?.ok_or("pods unavailable")?;
        let matches: Vec<_> = pods["items"]
            .as_array()
            .ok_or("missing pod list")?
            .iter()
            .filter(|p| {
                p.pointer("/metadata/ownerReferences")
                    .and_then(Value::as_array)
                    .is_some_and(|refs| refs.iter().any(|r| r["uid"] == uid))
            })
            .collect();
        if matches.len() != 1 {
            return Err("job does not have exactly one pod".into());
        }
        let pod = matches[0]
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .ok_or("pod name missing")?;
        let path = format!(
            "/api/v1/namespaces/{}/pods/{pod}/log?container=controller",
            self.namespace
        );
        Ok(self
            .request(reqwest::Method::GET, &path, None)
            .await?
            .error_for_status()?
            .text()
            .await?)
    }
    pub(crate) async fn start_job(&self, sequence: i64) -> Result<(), AnyError> {
        let mut template = self.job_template.clone();
        template["metadata"]["annotations"]["ququ-sequence"] = json!(sequence.to_string());
        let path = format!("/apis/batch/v1/namespaces/{}/jobs", self.namespace);
        self.request(reqwest::Method::POST, &path, Some(template))
            .await?
            .error_for_status()?;
        Ok(())
    }
}

impl crate::coordinator::Backend for Kubernetes {
    type JobHandle = Value;

    async fn update<F>(&self, edit: F) -> Result<Work, AnyError>
    where
        F: FnMut(&mut Work) -> bool + Send,
    {
        Kubernetes::update(self, edit).await
    }
    async fn job(&self) -> Result<(Job, Option<Self::JobHandle>), AnyError> {
        Kubernetes::job(self).await
    }
    fn job_sequence(job: &Self::JobHandle) -> Result<i64, AnyError> {
        Kubernetes::job_sequence(job)
    }
    async fn start_job(&self, sequence: i64) -> Result<(), AnyError> {
        Kubernetes::start_job(self, sequence).await
    }
    async fn delete_job(&self, job: &Self::JobHandle) -> Result<(), AnyError> {
        Kubernetes::delete_job(self, job).await
    }
    async fn job_log(&self, job: &Self::JobHandle) -> Result<String, AnyError> {
        Kubernetes::job_log(self, job).await
    }
}
