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
    if cbor_map_field(&call.arguments, "agents_md_path").is_some() {
        return false;
    }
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
                        if self.exact.as_ref() == Some(&name)
                            || (self.total == 1 && self.hits[0].name == name)
                        {
                            self.selected_prefix = Some((name, read));
                        } else if self.total > 1 && self.exact.is_none() {
                            self.selected_prefix = None;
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
        let selected = if self.total == 1 {
            self.hits.first().map(|hit| hit.name.clone())
        } else {
            self.exact.take()
        };
        if let Some(name) = selected {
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
                self.complete(host, result);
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
                        self.complete(host, result);
                    },
                );
            } else {
                let result = read_skill_by_name(host, &[skill], &name);
                self.complete(host, result);
            }
        } else {
            let result = skill_search_result(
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
            );
            self.complete(host, Ok(result));
        }
    }
}
