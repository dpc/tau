//! Stream owner reads through the ordinary matcher. Keep only ranked metadata
//! between replies, never the bodies of all the searched skills.

use super::*;

struct Query {
    cid: AgentId,
    call_id: ToolCallId,
    visible: ToolName,
    tool_type: ToolType,
    query: SkillSearchQuery,
    content: bool,
    revision: Option<(u64, tau_proto::AgentInitializationId, u64)>,
    skills: Vec<InternalSkill>,
    position: usize,
    hits: Vec<SkillSearchHit>,
    total: usize,
    exact: Option<String>,
    selected_prefix: Option<(String, tau_skills::LoadedSkillContent)>,
}

pub(super) fn start(
    host: &mut InternalToolHost<'_>,
    cid: &AgentId,
    call: &AgentToolCall,
    visible: &ToolName,
) -> bool {
    let Ok(query) = extract_skill_search_query(&call.arguments) else {
        return false;
    };
    let Ok(content) = query.extract_search_content(&call.arguments) else {
        return false;
    };
    let skills = host.discovered_skills(cid);
    if !skills
        .iter()
        .any(|skill| matches!(skill.source, InternalSkillSource::Owner { .. }))
    {
        return false;
    }
    Query {
        cid: cid.clone(),
        call_id: call.id.clone(),
        visible: visible.clone(),
        tool_type: call.tool_type,
        query,
        content,
        revision: host.skill_revision(cid),
        skills,
        position: 0,
        hits: vec![],
        total: 0,
        exact: None,
        selected_prefix: None,
    }
    .advance(host);
    true
}

impl Query {
    fn advance(mut self, host: &mut InternalToolHost<'_>) {
        if self.revision.is_none() || host.skill_revision(&self.cid) != self.revision {
            return self.fail(host, "skill inventory changed during search".into());
        }
        while let Some(skill) = self.skills.get(self.position).cloned() {
            self.position += 1;
            if self.content
                && !self.query.is_name_prefix
                && matches!(skill.source, InternalSkillSource::Owner { .. })
            {
                let selected = skill.clone();
                host.read_owner_skill(
                    self.cid.clone(),
                    self.call_id.clone(),
                    &selected,
                    move |host, read| {
                        let read = match read {
                            Ok(read) => read,
                            Err(error) => {
                                return self.fail(
                                    host,
                                    format!(
                                        "incomplete skill search: {}: {error}",
                                        skill.source.label()
                                    ),
                                );
                            }
                        };
                        let name = skill.name.clone();
                        let row =
                            search_skill_inputs(&[skill], &self.query, true, |_| Ok(read.clone()));
                        if let Some(error) = row.incomplete {
                            return self.fail(host, error);
                        }
                        self.merge(host, row);
                        if self.winner() == Some(name.as_str()) {
                            self.selected_prefix = Some((name, read));
                        }
                        self.advance(host);
                    },
                );
                return;
            }
            let row = search_discovered_skills(&[skill], &self.query, self.content);
            if let Some(error) = row.incomplete {
                return self.fail(host, error);
            }
            self.merge(host, row);
        }
        self.finish(host);
    }

    fn merge(&mut self, host: &mut InternalToolHost<'_>, row: SkillSearchOutcome) {
        for warning in row.warnings {
            host.emit_info_important(&warning);
        }
        for (path, warning) in row.frontmatter_warnings {
            host.emit_context_frontmatter_warning(&path, &warning);
        }
        self.total += row.total_matches;
        for hit in row.hits {
            if hit.name == self.query.trimmed_name {
                self.exact = Some(hit.name.clone());
            }
            self.hits.push(hit);
        }
        sort_skill_hits(&mut self.hits);
        self.hits.truncate(MAX_SKILL_SEARCH_MATCHES);
        if let Some((name, _)) = &self.selected_prefix
            && self.winner() != Some(name.as_str())
        {
            self.selected_prefix = None;
        }
    }

    fn winner(&self) -> Option<&str> {
        select_skill_hit(&self.hits, self.exact.as_deref())
    }

    fn fail(self, host: &mut InternalToolHost<'_>, message: String) {
        let display = Some(skill_error_display("search:", &message));
        self.complete(host, Err((message, display)));
    }

    fn complete(self, host: &mut InternalToolHost<'_>, result: SkillResult) {
        finish_skill_query(
            host,
            &self.cid,
            self.call_id,
            self.visible,
            self.tool_type,
            result,
        );
    }

    fn finish(mut self, host: &mut InternalToolHost<'_>) {
        if let Some(name) = self.winner().map(str::to_owned) {
            let skill = self
                .skills
                .iter()
                .find(|skill| skill.name == name)
                .expect("ranked skill")
                .clone();
            if let Some((selected, prefix)) = self.selected_prefix.take()
                && selected == name
            {
                let result = render_loaded_skill(host, &skill, prefix);
                self.complete_search(host, result.map(Some));
                return;
            }
            if matches!(skill.source, InternalSkillSource::Owner { .. }) {
                let selected = skill.clone();
                host.read_owner_skill(
                    self.cid.clone(),
                    self.call_id.clone(),
                    &selected,
                    move |host, read| {
                        let result = match read {
                            Ok(read) => render_loaded_skill(host, &skill, read),
                            Err(error) => {
                                Err((error.clone(), Some(skill_error_display(&name, &error))))
                            }
                        };
                        self.complete_search(host, result.map(Some));
                    },
                );
            } else {
                let result = read_skill_by_name(host, &[skill], &name);
                self.complete_search(host, result.map(Some));
            }
        } else {
            self.complete_search(host, Ok(None));
        }
    }

    fn complete_search(
        mut self,
        host: &mut InternalToolHost<'_>,
        loaded: SkillResult<Option<SkillOutput>>,
    ) {
        let result = loaded.map(|loaded| {
            skill_search_result(
                &self.query,
                self.content,
                SkillSearchOutcome {
                    incomplete: None,
                    frontmatter_warnings: vec![],
                    warnings: vec![],
                    hits: std::mem::take(&mut self.hits),
                    auto_load_name: None,
                    truncated: self.total > MAX_SKILL_SEARCH_MATCHES,
                    total_matches: self.total,
                },
                loaded,
            )
        });
        self.complete(host, result);
    }
}
