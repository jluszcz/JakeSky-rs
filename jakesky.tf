terraform {
  # 1.11 is the floor for lambda-utils, which uses write-only arguments.
  required_version = ">= 1.11"

  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 6.37"
    }
  }

  backend "s3" {
    bucket = "jluszcz-tf-state"
    key    = "jakesky"
    region = "us-east-2"

    # S3-native locking; no DynamoDB table required.
    use_lockfile = true
  }
}

# Sourced from environment variables named TF_VAR_${VAR_NAME}
variable "jakesky_skill_id" {}

variable "jakesky_latitude" {}

variable "jakesky_longitude" {}

variable "aws_region" {
  type    = string
  default = "us-east-1"
}

provider "aws" {
  region = var.aws_region
}

module "lambda" {
  source = "git::https://github.com/jluszcz/lambda-utils.git?ref=v1.3.0"

  name              = "jakesky"
  description       = "Retrieve local weather for commutes and lunchtime"
  github_repository = "jluszcz/JakeSky-rs"
  timeout           = 10
  # Lambda allocates CPU in proportion to memory. At 128 MB a request took
  # ~2s while using 25 MB, against Alexa's 8s limit.
  memory_size = 512

  # The account's shared model, from the AmazonWebServices repo's
  # /bedrock/model-id parameter, read at plan time.
  bedrock = true

  environment = {
    JAKESKY_LATITUDE  = var.jakesky_latitude
    JAKESKY_LONGITUDE = var.jakesky_longitude
  }

  secrets = ["JAKESKY_API_KEY"]
}

moved {
  from = aws_lambda_function.jakesky
  to   = module.lambda.aws_lambda_function.this
}

moved {
  from = aws_cloudwatch_log_group.jakesky_logs
  to   = module.lambda.aws_cloudwatch_log_group.this
}

moved {
  from = aws_iam_role.lambda
  to   = module.lambda.aws_iam_role.lambda
}

moved {
  from = aws_iam_role_policy_attachment.basic_execution_role_attachment
  to   = module.lambda.aws_iam_role_policy_attachment.basic_execution
}

moved {
  from = aws_iam_policy.github_deploy
  to   = module.lambda.aws_iam_policy.github_deploy
}

moved {
  from = aws_iam_role.github_deploy
  to   = module.lambda.aws_iam_role.github_deploy
}

moved {
  from = aws_iam_role_policy_attachment.github_deploy
  to   = module.lambda.aws_iam_role_policy_attachment.github_deploy
}

moved {
  from = aws_iam_policy.bedrock
  to   = module.lambda.aws_iam_policy.bedrock[0]
}

moved {
  from = aws_iam_role_policy_attachment.bedrock
  to   = module.lambda.aws_iam_role_policy_attachment.bedrock[0]
}

resource "aws_lambda_permission" "allow_alexa" {
  statement_id       = "AllowExecutionFromAlexa"
  action             = "lambda:InvokeFunction"
  function_name      = module.lambda.function_name
  principal          = "alexa-appkit.amazon.com"
  event_source_token = var.jakesky_skill_id
}

# The spoken apology (`report_or_apology` in src/lambda.rs) is a successful
# invocation, so the module's errors alarm never sees it. Count its log lines
# instead; the pattern matches the messages that function logs.
resource "aws_cloudwatch_log_metric_filter" "weather_unavailable" {
  name           = "jakesky-weather-unavailable"
  log_group_name = module.lambda.log_group_name
  pattern        = "{ $.level = \"ERROR\" && $.message = \"Weather fetch*\" }"

  metric_transformation {
    name      = "WeatherUnavailable"
    namespace = "JakeSky"
    value     = "1"
  }
}

data "aws_sns_topic" "alarms" {
  name = "alarms"
}

resource "aws_cloudwatch_metric_alarm" "weather_unavailable" {
  alarm_name        = "jakesky-weather-unavailable"
  alarm_description = "Lambda jakesky answered with the weather-unavailable apology. Logs: ${module.lambda.log_group_name}"

  namespace   = "JakeSky"
  metric_name = aws_cloudwatch_log_metric_filter.weather_unavailable.metric_transformation[0].name

  statistic           = "Sum"
  period              = 300
  evaluation_periods  = 1
  comparison_operator = "GreaterThanThreshold"
  threshold           = 0
  treat_missing_data  = "notBreaching"

  alarm_actions = [data.aws_sns_topic.alarms.arn]
}
