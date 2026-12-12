use super::*;

/// rig's record with every user message that holds tool results *and*
/// other content split in two: the results, then the rest. A run restarted
/// with a steered message as its prompt (AGE-2329) hands back a record in
/// which rig merged that prompt into the round's tool-result message; kept
/// merged, the round is no longer a tool round-trip to the readers that
/// render, export and count turns (`is_tool_result_message`). The wire is
/// the same either way: OpenAI-compatible requests send the results as
/// `tool` messages and the text as a user message after them.
pub(super) fn split_steered(messages: Vec<Message>) -> Vec<Message> {
    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        match message {
            Message::User { content }
                if content
                    .iter()
                    .any(|c| matches!(c, UserContent::ToolResult(_)))
                    && content
                        .iter()
                        .any(|c| !matches!(c, UserContent::ToolResult(_))) =>
            {
                let (results, rest): (Vec<_>, Vec<_>) = content
                    .into_iter()
                    .partition(|c| matches!(c, UserContent::ToolResult(_)));
                out.push(Message::User { content: results });
                out.push(Message::User { content: rest });
            }
            other => out.push(other),
        }
    }
    out
}

/// The messages of a run that failed with a provider error (transport, HTTP
/// status, malformed or unknown tool call): what its last model call was
/// sending, past the `history_len` the run started with, as the turn's
/// `TurnMessages`. rig hands a failed run's messages back to nobody, so
/// without this every tool round-trip of the run is lost and a retry
/// continues from a history that no longer shows the work (the offline
/// benchmark's "retry lost the task"). `None` for the errors that carry
/// their own record or end the run on purpose (`Other`: max turns,
/// cancellation), and when no call went out.
pub(super) fn failed_run_messages(
    err: &PromptError,
    recorder: &RequestRecorder,
    history_len: usize,
) -> Option<StreamChunk> {
    if classify_streaming_error(err) == StreamErrorKind::Other {
        return None;
    }
    let recorded = recorder.take()?;
    let messages = recorded.get(history_len..).filter(|m| !m.is_empty())?;
    Some(StreamChunk::TurnMessages(split_steered(messages.to_vec())))
}

/// The text a dropped image is replaced with, so the model knows content
/// was removed instead of silently seeing fewer items than it sent/expects.
pub(crate) const IMAGE_UNSUPPORTED_NOTE: &str =
    "[Image omitted: the current model does not accept image input.]";

/// Strip image content from a request the configured model cannot accept,
/// replacing each dropped image with a text note so the model (and a human
/// reading the transcript) can tell content was removed rather than just
/// silently missing. Covers images in the new message, in prior turns'
/// history (e.g. after switching mid-conversation to a text-only model),
/// and inside tool results (e.g. `pdf_to_image`, a screenshot attached on a
/// later turn). A no-op, and free of any clone, when `supports_images` is
/// true.
pub(super) fn strip_unsupported_images(
    history: Vec<Message>,
    contents: Vec<UserContent>,
    supports_images: bool,
) -> (Vec<Message>, Vec<UserContent>) {
    if supports_images {
        return (history, contents);
    }

    let strip_user_content = |items: Vec<UserContent>| -> Vec<UserContent> {
        items
            .into_iter()
            .map(|item| match item {
                UserContent::Image(_) => UserContent::Text(Text::new(IMAGE_UNSUPPORTED_NOTE)),
                UserContent::ToolResult(mut result) => {
                    result.content = result
                        .content
                        .into_iter()
                        .map(|c| match c {
                            ToolResultContent::Image(_) => {
                                ToolResultContent::Text(Text::new(IMAGE_UNSUPPORTED_NOTE))
                            }
                            other => other,
                        })
                        .collect();
                    UserContent::ToolResult(result)
                }
                other => other,
            })
            .collect()
    };

    let history = history
        .into_iter()
        .map(|message| match message {
            Message::User { content } => Message::User {
                content: strip_user_content(content),
            },
            other => other,
        })
        .collect();
    let contents = strip_user_content(contents);

    (history, contents)
}

/// How many times one turn answers a provider's refusal of an image by
/// sending the request again without images (AGE-2178). Once is the usual
/// case; the agent is text-only from then on, but an image a tool returns
/// later in the same run reaches the provider before the next turn strips
/// it up front.
pub(super) const MAX_IMAGE_REFUSAL_RECOVERIES: usize = 2;

/// How a provider says its model takes no images at all, lowercase: vLLM
/// serving a model with `--limit-mm-per-prompt '{"image":0}'`, OpenAI's
/// text-only chat models, and the wording vision-less OpenAI-compatible
/// servers and OpenRouter use. A refusal of one image (too large, a bad
/// format) is not one: the model takes images, just not that one.
const NO_IMAGE_INPUT: &[&str] = &[
    "at most 0 image",
    "image_url is only supported by certain models",
    "does not support image",
    "doesn't support image",
    "support image input",
];

/// Whether `err` is the provider refusing the request because its model
/// takes no images (a 400, or OpenRouter's 404 when no endpoint of the
/// model does, whose body says so, see [`NO_IMAGE_INPUT`]). Sending it again
/// unchanged can only fail the same way.
pub(super) fn is_image_refusal(err: &PromptError) -> bool {
    err.provider_response_status()
        .is_some_and(|status| matches!(status.as_u16(), 400 | 404))
        && err.provider_response_body().is_some_and(|body| {
            let body = body.to_ascii_lowercase();
            NO_IMAGE_INPUT.iter().any(|phrase| body.contains(phrase))
        })
}

/// The request `sent` (history, then the prompt last) with every image
/// replaced by [`IMAGE_UNSUPPORTED_NOTE`], split into history and prompt.
/// `Err(sent)` back, unchanged, when it carries no image or does not end on
/// a user message, so a refusal that is not about this request's images is
/// reported as it was.
pub(super) fn without_images(sent: Vec<Message>) -> Result<(Vec<Message>, Message), Vec<Message>> {
    let is_image = |content: &UserContent| match content {
        UserContent::Image(_) => true,
        UserContent::ToolResult(result) => result
            .content
            .iter()
            .any(|c| matches!(c, ToolResultContent::Image(_))),
        _ => false,
    };
    let carries_image = sent.iter().any(|message| match message {
        Message::User { content } => content.iter().any(is_image),
        _ => false,
    });
    if !carries_image || !matches!(sent.last(), Some(Message::User { .. })) {
        return Err(sent);
    }
    let mut history = sent;
    let Some(Message::User { content }) = history.pop() else {
        unreachable!("checked above: the request ends on a user message");
    };
    let (history, content) = strip_unsupported_images(history, content, false);
    Ok((history, Message::User { content }))
}
