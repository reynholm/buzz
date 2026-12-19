//! User-deletion routing. The store owns the lock and atomic writes; this module
//! interprets the saved user inventory, history, and handler results.
use super::workflow::{decision, invalid, Progress, Step, INITIAL_STAGE};
use buzz_db::entity_deletion::{EntityRequest, EntityStage, NewEntityStage, StageTransition};
use buzz_db::user_deletion::UserDeletionInventory as Inventory;
use buzz_db::Result;

pub(in crate::user) fn decide_next(
    request: &EntityRequest,
    history: &[EntityStage],
) -> Result<StageTransition> {
    let inventory = Inventory::read(request)?;
    if !inventory.is_simulation() {
        return Err(invalid("simulation requires an original inventory"));
    }
    let mut progress = Progress::rebuild(request, &inventory, history)?;
    if request.status == "completed" {
        if !progress.terminal || progress.current.is_some() {
            return Err(invalid("completed request has inconsistent stage history"));
        }
        return Ok(StageTransition::Finished);
    }
    let Some(current) = progress.current.take() else {
        if request.status != "approved" || !history.is_empty() {
            return Err(invalid(
                "started request has no current stage or terminal outcome",
            ));
        }
        return Ok(StageTransition::Initialize(saved_stage(
            request,
            &inventory,
            Step {
                name: INITIAL_STAGE,
                community: None,
            },
        )?));
    };
    match current.status.as_str() {
        "pending" | "running" | "failed" => Ok(StageTransition::Resume(current.id)),
        "completed" => {
            let outcome = decision(&current)?;
            let successor = progress.apply(&inventory, &current, outcome)?;
            if successor.is_none()
                && progress.completed_communities.len() != inventory.communities.len()
            {
                return Err(invalid("terminal transition leaves uncovered communities"));
            }
            Ok(StageTransition::Advance {
                previous: current.id,
                decision: serde_json::to_value(outcome)?,
                successor: successor
                    .map(|step| saved_stage(request, &inventory, step))
                    .transpose()?,
            })
        }
        _ => Err(invalid("unknown current stage status")),
    }
}

fn saved_stage(
    request: &EntityRequest,
    inventory: &Inventory,
    step: Step,
) -> Result<NewEntityStage> {
    Ok(NewEntityStage {
        stage: step.name.to_owned(),
        community: step.community,
        inputs: inventory.inputs(&request.target, step.community)?,
        warning: None,
    })
}
